//! Workspace AI provider API keys: encrypted at rest with AES-256-GCM under
//! the server's `AI_KEY_ENCRYPTION_KEY`, never returned to clients (only the
//! last 4 characters, to show which key is saved).

use aes_gcm::{
    aead::{Aead, KeyInit},
    Aes256Gcm, Nonce,
};
use base64::{engine::general_purpose::STANDARD, Engine};
use chrono::{DateTime, Utc};
use serde::Serialize;
use sqlx::{FromRow, PgPool};

use super::provider::AiProvider;
use crate::error::{AppError, AppResult};

const NONCE_LEN: usize = 12;

/// Encrypts and decrypts saved keys.
#[derive(Clone)]
pub struct KeyCipher {
    cipher: Aes256Gcm,
}

impl KeyCipher {
    /// From `AI_KEY_ENCRYPTION_KEY`: base64 of exactly 32 bytes.
    pub fn from_config(value: Option<&str>) -> AppResult<Self> {
        let raw = value.ok_or_else(|| {
            AppError::ServiceUnavailable(
                "Saving a key for the whole workspace isn't set up on this server yet. You can still use a key saved in this browser.".into(),
            )
        })?;
        let bytes = STANDARD.decode(raw.trim()).map_err(|_| {
            AppError::Internal(anyhow::anyhow!(
                "AI_KEY_ENCRYPTION_KEY is not valid base64."
            ))
        })?;
        if bytes.len() != 32 {
            return Err(AppError::Internal(anyhow::anyhow!(
                "AI_KEY_ENCRYPTION_KEY must decode to 32 bytes."
            )));
        }
        let cipher = Aes256Gcm::new_from_slice(&bytes).map_err(|_| {
            AppError::Internal(anyhow::anyhow!(
                "AI_KEY_ENCRYPTION_KEY must decode to 32 bytes."
            ))
        })?;
        Ok(Self { cipher })
    }

    fn encrypt(&self, plaintext: &str) -> AppResult<(Vec<u8>, Vec<u8>)> {
        let mut nonce = [0u8; NONCE_LEN];
        rand::fill(&mut nonce);
        let ciphertext = self
            .cipher
            .encrypt(&Nonce::from(nonce), plaintext.as_bytes())
            .map_err(|_| AppError::Internal(anyhow::anyhow!("Could not encrypt the API key.")))?;
        Ok((ciphertext, nonce.to_vec()))
    }

    fn decrypt(&self, ciphertext: &[u8], nonce: &[u8]) -> AppResult<String> {
        if nonce.len() != NONCE_LEN {
            return Err(AppError::Internal(anyhow::anyhow!(
                "A saved API key is corrupt."
            )));
        }
        let plaintext = self
            .cipher
            .decrypt(
                &Nonce::try_from(nonce)
                    .map_err(|_| AppError::Internal(anyhow::anyhow!("A saved API key is corrupt.")))?,
                ciphertext,
            )
            .map_err(|_| {
                AppError::Internal(anyhow::anyhow!("A saved API key can't be read. It may have been saved with a different server key."))
            })?;
        String::from_utf8(plaintext)
            .map_err(|_| AppError::Internal(anyhow::anyhow!("A saved API key is corrupt.")))
    }
}

fn hint(key: &str) -> String {
    let tail: String = key
        .chars()
        .rev()
        .take(4)
        .collect::<Vec<_>>()
        .into_iter()
        .rev()
        .collect();
    format!("…{tail}")
}

/// What members see about a workspace's saved key.
#[derive(Debug, Serialize, FromRow)]
#[serde(rename_all = "camelCase")]
pub struct SavedKeyInfo {
    /// `anthropic`, `openai` or `xai`.
    pub provider: String,
    pub key_hint: String,
    pub updated_at: DateTime<Utc>,
    pub updated_by_name: Option<String>,
}

pub async fn saved_key_info(db: &PgPool, workspace_id: &str) -> AppResult<Option<SavedKeyInfo>> {
    Ok(sqlx::query_as::<_, SavedKeyInfo>(
        "SELECT k.provider, k.key_hint, k.updated_at, COALESCE(NULLIF(u.name,''), u.email) AS updated_by_name
         FROM workspace_ai_keys k LEFT JOIN users u ON u.id=k.updated_by
         WHERE k.workspace_id=$1",
    )
    .bind(workspace_id)
    .fetch_optional(db)
    .await?)
}

pub async fn save_key(
    db: &PgPool,
    cipher: &KeyCipher,
    workspace_id: &str,
    user_id: &str,
    provider: AiProvider,
    key: &str,
) -> AppResult<SavedKeyInfo> {
    let (ciphertext, nonce) = cipher.encrypt(key)?;
    sqlx::query(
        "INSERT INTO workspace_ai_keys(workspace_id,provider,ciphertext,nonce,key_hint,updated_by,updated_at)
         VALUES($1,$2,$3,$4,$5,$6,now())
         ON CONFLICT (workspace_id) DO UPDATE
         SET provider=EXCLUDED.provider, ciphertext=EXCLUDED.ciphertext, nonce=EXCLUDED.nonce, key_hint=EXCLUDED.key_hint,
             updated_by=EXCLUDED.updated_by, updated_at=now()",
    )
    .bind(workspace_id)
    .bind(provider.id())
    .bind(ciphertext)
    .bind(nonce)
    .bind(hint(key))
    .bind(user_id)
    .execute(db)
    .await?;
    saved_key_info(db, workspace_id)
        .await?
        .ok_or_else(|| AppError::Internal(anyhow::anyhow!("The saved key disappeared.")))
}

pub async fn delete_key(db: &PgPool, workspace_id: &str) -> AppResult<bool> {
    let deleted = sqlx::query("DELETE FROM workspace_ai_keys WHERE workspace_id=$1")
        .bind(workspace_id)
        .execute(db)
        .await?;
    Ok(deleted.rows_affected() > 0)
}

/// The workspace's saved key, decrypted, and its provider, if it has one.
pub async fn load_key(
    db: &PgPool,
    cipher: &KeyCipher,
    workspace_id: &str,
) -> AppResult<Option<(AiProvider, String)>> {
    let row: Option<(String, Vec<u8>, Vec<u8>)> = sqlx::query_as(
        "SELECT provider, ciphertext, nonce FROM workspace_ai_keys WHERE workspace_id=$1",
    )
    .bind(workspace_id)
    .fetch_optional(db)
    .await?;
    let Some((provider, ciphertext, nonce)) = row else {
        return Ok(None);
    };
    let provider = AiProvider::from_id(&provider).ok_or_else(|| {
        AppError::Internal(anyhow::anyhow!(
            "A saved API key names an unknown provider."
        ))
    })?;
    Ok(Some((provider, cipher.decrypt(&ciphertext, &nonce)?)))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn cipher() -> KeyCipher {
        KeyCipher::from_config(Some(&STANDARD.encode([7u8; 32]))).unwrap()
    }

    #[test]
    fn round_trips_and_uses_a_fresh_nonce_each_time() {
        let cipher = cipher();
        let (first, nonce_a) = cipher.encrypt("sk-ant-api03-secret").unwrap();
        let (second, nonce_b) = cipher.encrypt("sk-ant-api03-secret").unwrap();
        assert_ne!(nonce_a, nonce_b);
        assert_ne!(first, second);
        assert!(!first.windows(6).any(|w| w == b"secret"));
        assert_eq!(
            cipher.decrypt(&first, &nonce_a).unwrap(),
            "sk-ant-api03-secret"
        );
    }

    #[test]
    fn another_server_key_cannot_read_it() {
        let (ciphertext, nonce) = cipher().encrypt("sk-ant-api03-secret").unwrap();
        let other = KeyCipher::from_config(Some(&STANDARD.encode([8u8; 32]))).unwrap();
        assert!(other.decrypt(&ciphertext, &nonce).is_err());
    }

    #[test]
    fn rejects_bad_server_keys_and_missing_config() {
        assert!(matches!(
            KeyCipher::from_config(None),
            Err(AppError::ServiceUnavailable(_))
        ));
        assert!(KeyCipher::from_config(Some("not base64!")).is_err());
        assert!(KeyCipher::from_config(Some(&STANDARD.encode([1u8; 16]))).is_err());
    }

    #[test]
    fn hints_the_last_four_characters() {
        assert_eq!(hint("sk-ant-api03-abcd1234"), "…1234");
    }

    #[tokio::test]
    #[ignore = "requires explicit loopback DASHBOARD_TEST_DATABASE_URL ending in _test"]
    async fn saves_replaces_reads_and_removes_a_workspace_key() {
        use crate::workspaces::integration_tests::{pro_workspace, test_db, user};
        let db = test_db().await;
        user(&db, "owner").await;
        pro_workspace(&db, "acme", "owner", 1, "MONTH").await;
        let cipher = cipher();
        assert!(saved_key_info(&db, "acme").await.unwrap().is_none());
        assert!(load_key(&db, &cipher, "acme").await.unwrap().is_none());

        let saved = save_key(
            &db,
            &cipher,
            "acme",
            "owner",
            AiProvider::Anthropic,
            "sk-ant-api03-first1111",
        )
        .await
        .unwrap();
        assert_eq!(saved.provider, "anthropic");
        assert_eq!(saved.key_hint, "…1111");
        assert_eq!(saved.updated_by_name.as_deref(), Some("owner"));
        save_key(
            &db,
            &cipher,
            "acme",
            "owner",
            AiProvider::Anthropic,
            "sk-ant-api03-second2222",
        )
        .await
        .unwrap();
        assert_eq!(
            load_key(&db, &cipher, "acme").await.unwrap(),
            Some((AiProvider::Anthropic, "sk-ant-api03-second2222".to_string()))
        );
        // Only ciphertext is stored.
        let stored: Vec<u8> = sqlx::query_scalar(
            "SELECT ciphertext FROM workspace_ai_keys WHERE workspace_id='acme'",
        )
        .fetch_one(&db)
        .await
        .unwrap();
        assert!(!stored.windows(6).any(|window| window == b"second"));

        assert!(delete_key(&db, "acme").await.unwrap());
        assert!(!delete_key(&db, "acme").await.unwrap());
        assert!(load_key(&db, &cipher, "acme").await.unwrap().is_none());
    }
}

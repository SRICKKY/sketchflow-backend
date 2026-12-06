//! Email bodies. Each message has an HTML part, built from tables and inline
//! styles so it renders in mail clients, and a plain-text part with the same
//! words. Colours are the app's own (`--primary`, `--ink`, `--link`).

use super::Email;

const PRIMARY: &str = "#2dd4bf";
const INK: &str = "#131b2e";
const BODY: &str = "#445267";
const MUTED: &str = "#64748b";
const LINE: &str = "#d4e6e1";
const CANVAS: &str = "#f5faf8";
const LINK: &str = "#0f766e";
const SUPPORT: &str = "help@sketchflow.online";

/// Sent once, after an account is created with a password, Google or GitHub.
pub fn welcome(to: &str, name: Option<&str>, dashboard_url: &str) -> Email {
    let greeting = greeting(name);
    let text = format!(
        "{greeting}\n\n\
         Welcome to SketchFlow. Your account is ready.\n\n\
         Start a board and sketch, diagram or plan with your team in real time:\n\
         {dashboard_url}\n\n\
         Questions? Reply to this email or write to {SUPPORT}.\n\n\
         The SketchFlow team\n"
    );
    let html = layout(
        "Welcome to SketchFlow",
        &format!(
            "{}{}{}{}",
            paragraph(&escape(&greeting)),
            paragraph("Welcome to SketchFlow. Your account is ready."),
            paragraph("Start a board and sketch, diagram or plan with your team in real time."),
            button("Open your dashboard", dashboard_url),
        ),
    );
    Email {
        to: to.to_owned(),
        subject: "Welcome to SketchFlow".to_owned(),
        html,
        text,
    }
}

/// Carries a single-use link that sets a new password.
pub fn password_reset(to: &str, name: Option<&str>, reset_url: &str, minutes: i64) -> Email {
    let greeting = greeting(name);
    let text = format!(
        "{greeting}\n\n\
         We received a request to reset the password for your SketchFlow account.\n\n\
         Choose a new password here:\n{reset_url}\n\n\
         This link works once and expires in {minutes} minutes. Resetting your \
         password signs you out on every other device.\n\n\
         If you didn't ask for this, you can ignore this email: your password \
         won't change.\n\n\
         The SketchFlow team\n"
    );
    let html = layout(
        "Reset your password",
        &format!(
            "{}{}{}{}{}",
            paragraph(&escape(&greeting)),
            paragraph("We received a request to reset the password for your SketchFlow account."),
            button("Choose a new password", reset_url),
            paragraph(&format!(
                "This link works once and expires in {minutes} minutes. Resetting your \
                 password signs you out on every other device."
            )),
            paragraph(
                "If you didn't ask for this, you can ignore this email: your password won't change."
            ),
        ),
    );
    Email {
        to: to.to_owned(),
        subject: "Reset your SketchFlow password".to_owned(),
        html,
        text,
    }
}

fn greeting(name: Option<&str>) -> String {
    match name.map(str::trim).filter(|name| !name.is_empty()) {
        Some(name) => format!("Hi {name},"),
        None => "Hi,".to_owned(),
    }
}

fn paragraph(html: &str) -> String {
    format!(
        r#"<p style="margin:0 0 16px;font-size:15px;line-height:24px;color:{BODY};">{html}</p>"#
    )
}

fn button(label: &str, url: &str) -> String {
    let url = escape(url);
    format!(
        r#"<table role="presentation" cellpadding="0" cellspacing="0" style="margin:8px 0 24px;"><tr><td style="border-radius:8px;background:{PRIMARY};"><a href="{url}" style="display:inline-block;padding:12px 22px;font-size:15px;font-weight:600;color:{INK};text-decoration:none;border-radius:8px;">{label}</a></td></tr></table><p style="margin:0 0 16px;font-size:13px;line-height:20px;color:{MUTED};">If the button doesn't work, paste this link into your browser:<br><a href="{url}" style="color:{LINK};word-break:break-all;">{url}</a></p>"#
    )
}

fn layout(title: &str, content: &str) -> String {
    format!(
        r#"<!DOCTYPE html>
<html lang="en">
<head>
<meta charset="utf-8">
<meta name="viewport" content="width=device-width,initial-scale=1">
<title>{title}</title>
</head>
<body style="margin:0;padding:0;background:{CANVAS};font-family:-apple-system,BlinkMacSystemFont,'Segoe UI',Roboto,Helvetica,Arial,sans-serif;">
<table role="presentation" width="100%" cellpadding="0" cellspacing="0" style="background:{CANVAS};">
<tr><td align="center" style="padding:32px 16px;">
<table role="presentation" width="100%" cellpadding="0" cellspacing="0" style="max-width:520px;background:#ffffff;border:1px solid {LINE};border-radius:12px;">
<tr><td style="padding:32px 32px 8px;">
<p style="margin:0 0 24px;font-size:18px;font-weight:700;color:{INK};">SketchFlow</p>
<h1 style="margin:0 0 20px;font-size:22px;line-height:30px;color:{INK};">{title}</h1>
{content}
</td></tr>
</table>
<p style="margin:16px 0 0;font-size:12px;line-height:18px;color:{MUTED};">SketchFlow · <a href="mailto:{SUPPORT}" style="color:{LINK};">{SUPPORT}</a></p>
</td></tr>
</table>
</body>
</html>
"#
    )
}

/// Escapes text for an HTML body or a double-quoted attribute.
fn escape(value: &str) -> String {
    let mut escaped = String::with_capacity(value.len());
    for character in value.chars() {
        match character {
            '&' => escaped.push_str("&amp;"),
            '<' => escaped.push_str("&lt;"),
            '>' => escaped.push_str("&gt;"),
            '"' => escaped.push_str("&quot;"),
            '\'' => escaped.push_str("&#39;"),
            _ => escaped.push(character),
        }
    }
    escaped
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn names_are_escaped_in_html_only() {
        let email = welcome(
            "a@example.com",
            Some("<b>Ann</b> & co"),
            "https://sketchflow.online/dashboard",
        );
        assert!(email.html.contains("Hi &lt;b&gt;Ann&lt;/b&gt; &amp; co,"));
        assert!(!email.html.contains("<b>Ann</b>"));
        assert!(email.text.starts_with("Hi <b>Ann</b> & co,"));
    }

    #[test]
    fn reset_email_carries_the_link_and_expiry() {
        let url = "https://sketchflow.online/reset-password?token=abc&x=1";
        let email = password_reset("a@example.com", None, url, 60);
        assert!(email.text.starts_with("Hi,"));
        assert!(email.text.contains(url));
        assert!(email.text.contains("60 minutes"));
        assert!(email
            .html
            .contains("https://sketchflow.online/reset-password?token=abc&amp;x=1"));
    }
}

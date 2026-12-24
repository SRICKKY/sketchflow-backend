//! Email bodies. Each message has an HTML part, built from tables and inline
//! styles so it renders in mail clients, and a plain-text part with the same
//! words.
//!
//! The look follows the app's BoardUI screens: a white card with a hairline
//! border on a quiet grey page, neutral text, and one teal button (the
//! sign-in screen's primary button, at a shade that keeps white text above
//! 4.5:1). Mail clients drop inline SVG and web fonts often enough that the
//! brand is a text wordmark and the type is the system stack.

use super::Email;

const ACCENT: &str = "#0f766e";
const INK: &str = "#0a0a0a";
const BODY: &str = "#404040";
const MUTED: &str = "#737373";
const BORDER: &str = "#e5e5e5";
const PANEL: &str = "#f5f5f5";
const PAGE: &str = "#f4f6f6";
const SUPPORT: &str = "help@sketchflow.online";
const FONT: &str = "-apple-system,BlinkMacSystemFont,'Segoe UI',Roboto,Helvetica,Arial,sans-serif";

/// Sent once, after an account is created with a password, Google or GitHub.
pub fn welcome(to: &str, name: Option<&str>, dashboard_url: &str) -> Email {
    let greeting = greeting(name);
    let text = format!(
        "{greeting}\n\n\
         Your SketchFlow account is ready. Start a board and sketch, diagram or \
         plan with your team in real time:\n\
         {dashboard_url}\n\n\
         A few ways to begin:\n\
         - Start from a template: system designs, flowcharts, schemas and more.\n\
         - Invite your team: share a board and edit it together, live.\n\
         - Bring your AI assistant: connect it over MCP and let it draw for you.\n\n\
         Questions? Reply to this email or write to {SUPPORT}.\n\n\
         The SketchFlow team\n\n\
         You received this email because you created a SketchFlow account.\n"
    );
    let html = layout(
        "Welcome to SketchFlow",
        "Your account is ready. Start your first board.",
        &format!(
            "{}{}{}{}",
            paragraph(&escape(&greeting)),
            paragraph(
                "Your SketchFlow account is ready. Start a board and sketch, \
                 diagram or plan with your team in real time."
            ),
            button("Open your dashboard", dashboard_url),
            steps(&[
                (
                    "Start from a template",
                    "System designs, flowcharts, schemas and more.",
                ),
                (
                    "Invite your team",
                    "Share a board and edit it together, live."
                ),
                (
                    "Bring your AI assistant",
                    "Connect it over MCP and let it draw for you.",
                ),
            ]),
        ),
        &format!(
            "Questions? Reply to this email or write to {}.",
            mail_link(SUPPORT)
        ),
        "You received this email because you created a SketchFlow account.",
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
         The SketchFlow team\n\n\
         You received this email because someone asked to reset the password \
         for this address.\n"
    );
    let html = layout(
        "Reset your password",
        &format!("Choose a new password. This link expires in {minutes} minutes."),
        &format!(
            "{}{}{}{}",
            paragraph(&escape(&greeting)),
            paragraph("We received a request to reset the password for your SketchFlow account."),
            button("Choose a new password", reset_url),
            note(&format!(
                "This link works once and expires in {minutes} minutes. Resetting your \
                 password signs you out on every other device."
            )),
        ),
        "If you didn't ask for this, you can ignore this email: your password won't change.",
        "You received this email because someone asked to reset the password for this address.",
    );
    Email {
        to: to.to_owned(),
        subject: "Reset your SketchFlow password".to_owned(),
        html,
        text,
    }
}

/// An invitation to join a workspace.
pub fn workspace_invitation(
    to: &str,
    inviter: Option<&str>,
    workspace: &str,
    role: &str,
    accept_url: &str,
    days: i64,
) -> Email {
    let who = inviter.unwrap_or("A teammate");
    let seat = if role == "GUEST" {
        "as a guest who can view its boards"
    } else {
        "to sketch and plan together"
    };
    let text = format!(
        "Hi,\n\n\
         {who} invited you to the {workspace} workspace on SketchFlow, {seat}.\n\n\
         Accept the invitation:\n{accept_url}\n\n\
         The link works for {days} days. You don't pay anything to join.\n\n\
         The SketchFlow team\n\n\
         You received this email because someone invited {to} to a SketchFlow workspace.\n"
    );
    let html = layout(
        &format!("Join {} on SketchFlow", escape(workspace)),
        &format!("{} invited you to {}.", escape(who), escape(workspace)),
        &format!(
            "{}{}{}",
            paragraph(&format!(
                "{} invited you to the <strong>{}</strong> workspace on SketchFlow, {}.",
                escape(who),
                escape(workspace),
                seat
            )),
            button("Accept invitation", accept_url),
            note(&format!(
                "The link works for {days} days. You don't pay anything to join."
            )),
        ),
        &format!("Questions? Write to {}.", mail_link(SUPPORT)),
        &format!(
            "You received this email because someone invited {} to a SketchFlow workspace.",
            escape(to)
        ),
    );
    Email {
        to: to.to_owned(),
        subject: format!("{who} invited you to {workspace} on SketchFlow"),
        html,
        text,
    }
}

/// A billing notice to a workspace owner or admin.
pub fn billing_notice(
    to: &str,
    name: Option<&str>,
    subject: &str,
    lines: &[String],
    action_label: &str,
    action_url: &str,
) -> Email {
    let greeting = greeting(name);
    let body = lines.join("\n\n");
    let text = format!(
        "{greeting}\n\n{body}\n\n{action_label}:\n{action_url}\n\n\
         Questions? Reply to this email or write to {SUPPORT}.\n\n\
         The SketchFlow team\n\n\
         You received this email because you manage billing for a SketchFlow workspace.\n"
    );
    let paragraphs: String = lines.iter().map(|line| paragraph(&escape(line))).collect();
    let html = layout(
        subject,
        lines.first().map(String::as_str).unwrap_or(subject),
        &format!(
            "{}{}{}",
            paragraph(&escape(&greeting)),
            paragraphs,
            button(action_label, action_url)
        ),
        &format!(
            "Questions? Reply to this email or write to {}.",
            mail_link(SUPPORT)
        ),
        "You received this email because you manage billing for a SketchFlow workspace.",
    );
    Email {
        to: to.to_owned(),
        subject: subject.to_owned(),
        html,
        text,
    }
}

/// Someone @mentioned the recipient in a comment on a board.
pub fn comment_mention(
    to: &str,
    name: Option<&str>,
    actor: &str,
    board: &str,
    comment: &str,
    board_url: &str,
) -> Email {
    let greeting = greeting(name);
    let excerpt = comment_excerpt(comment);
    let text = format!(
        "{greeting}\n\n\
         {actor} mentioned you in a comment on {board}:\n\n\
         \"{excerpt}\"\n\n\
         Open the comment:\n{board_url}\n\n\
         The SketchFlow team\n\n\
         You received this email because {to} was mentioned on a SketchFlow board and \
         the workspace has mention emails turned on.\n"
    );
    let html = layout(
        &format!("{} mentioned you on {}", escape(actor), escape(board)),
        &format!("{}: {}", escape(actor), escape(&excerpt)),
        &format!(
            "{}{}{}{}",
            paragraph(&escape(&greeting)),
            paragraph(&format!(
                "{} mentioned you in a comment on <strong>{}</strong>:",
                escape(actor),
                escape(board)
            )),
            note(&escape(&excerpt).replace('\n', "<br>")),
            button("Open the comment", board_url),
        ),
        &format!("Questions? Write to {}.", mail_link(SUPPORT)),
        &format!(
            "You received this email because {} was mentioned on a SketchFlow board and the \
             workspace has mention emails turned on.",
            escape(to)
        ),
    );
    Email {
        to: to.to_owned(),
        subject: format!("{actor} mentioned you on {board}"),
        html,
        text,
    }
}

/// The comment, cut to a length that reads well in an inbox.
fn comment_excerpt(comment: &str) -> String {
    const MAX: usize = 280;
    let trimmed = comment.trim();
    if trimmed.chars().count() <= MAX {
        return trimmed.to_owned();
    }
    let cut: String = trimmed.chars().take(MAX).collect();
    format!("{}…", cut.trim_end())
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

/// The primary action, and the same link as text for clients that block
/// buttons or for copying into another browser.
fn button(label: &str, url: &str) -> String {
    let url = escape(url);
    format!(
        r#"<table role="presentation" cellpadding="0" cellspacing="0" border="0" style="margin:8px 0 24px;"><tr><td align="center" bgcolor="{ACCENT}" style="border-radius:10px;background:{ACCENT};"><a href="{url}" target="_blank" style="display:inline-block;padding:11px 20px;font-family:{FONT};font-size:15px;line-height:22px;font-weight:600;color:#ffffff;text-decoration:none;border-radius:10px;">{label}</a></td></tr></table>"#
    ) + &format!(
        r#"<p style="margin:0 0 24px;font-size:13px;line-height:20px;color:{MUTED};">Or paste this link into your browser:<br><a href="{url}" target="_blank" style="color:{ACCENT};word-break:break-all;">{url}</a></p>"#
    )
}

/// A quiet panel for the small print that matters (expiry, side effects).
fn note(html: &str) -> String {
    format!(
        r#"<table role="presentation" width="100%" cellpadding="0" cellspacing="0" border="0" style="margin:0 0 8px;"><tr><td style="padding:12px 16px;border-radius:10px;background:{PANEL};font-size:13px;line-height:20px;color:{BODY};">{html}</td></tr></table>"#
    )
}

/// Short title-and-line rows under a hairline, for what to do next.
fn steps(rows: &[(&str, &str)]) -> String {
    let rows: String = rows
        .iter()
        .map(|(title, detail)| {
            format!(
                r#"<tr><td width="20" valign="top" style="padding:12px 0 0;font-size:15px;line-height:22px;color:{ACCENT};">&#10003;</td><td valign="top" style="padding:12px 0 0;"><p style="margin:0;font-size:14px;line-height:22px;font-weight:600;color:{INK};">{title}</p><p style="margin:0;font-size:14px;line-height:20px;color:{MUTED};">{detail}</p></td></tr>"#
            )
        })
        .collect();
    format!(
        r#"<table role="presentation" width="100%" cellpadding="0" cellspacing="0" border="0" style="margin:0 0 8px;border-top:1px solid {BORDER};">{rows}</table>"#
    )
}

fn mail_link(address: &str) -> String {
    format!(
        r#"<a href="mailto:{address}" style="color:{ACCENT};text-decoration:none;">{address}</a>"#
    )
}

/// The page: preview text, wordmark, the card with title and content, a
/// closing line inside the card, and why the mail was sent under it.
fn layout(title: &str, preheader: &str, content: &str, closing: &str, reason: &str) -> String {
    format!(
        r#"<!DOCTYPE html>
<html lang="en">
<head>
<meta charset="utf-8">
<meta name="viewport" content="width=device-width,initial-scale=1">
<meta name="color-scheme" content="light">
<meta name="supported-color-schemes" content="light">
<title>{title}</title>
</head>
<body style="margin:0;padding:0;background:{PAGE};font-family:{FONT};-webkit-font-smoothing:antialiased;">
<div style="display:none;max-height:0;overflow:hidden;opacity:0;color:transparent;">{preheader}</div>
<table role="presentation" width="100%" cellpadding="0" cellspacing="0" border="0" style="background:{PAGE};">
<tr><td align="center" style="padding:40px 16px;">
<table role="presentation" width="100%" cellpadding="0" cellspacing="0" border="0" style="max-width:520px;">
<tr><td style="padding:0 4px 20px;font-family:{FONT};font-size:17px;line-height:24px;font-weight:700;letter-spacing:-0.01em;color:{INK};">SketchFlow</td></tr>
<tr><td style="padding:36px 36px 28px;background:#ffffff;border:1px solid {BORDER};border-radius:16px;font-family:{FONT};">
<h1 style="margin:0 0 20px;font-size:22px;line-height:30px;font-weight:600;letter-spacing:-0.01em;color:{INK};">{title}</h1>
{content}
<p style="margin:20px 0 0;padding-top:20px;border-top:1px solid {BORDER};font-size:13px;line-height:20px;color:{MUTED};">{closing}</p>
</td></tr>
<tr><td style="padding:20px 4px 0;font-family:{FONT};font-size:12px;line-height:18px;color:{MUTED};">{reason}<br>SketchFlow &middot; {support}</td></tr>
</table>
</td></tr>
</table>
</body>
</html>
"#,
        support = mail_link(SUPPORT),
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
    fn mention_email_quotes_the_comment_and_links_to_it() {
        let url = "https://sketchflow.online/board/b1?comment=c1";
        let email = comment_mention(
            "sam@example.com",
            Some("Sam"),
            "Ana <Ruiz>",
            "Q3 plan",
            "@Sam can you check the <numbers>?",
            url,
        );
        assert_eq!(email.subject, "Ana <Ruiz> mentioned you on Q3 plan");
        assert!(email.text.starts_with("Hi Sam,"));
        assert!(email.text.contains("\"@Sam can you check the <numbers>?\""));
        assert!(email.text.contains(url));
        assert!(email.html.contains("Ana &lt;Ruiz&gt; mentioned you"));
        assert!(email.html.contains("check the &lt;numbers&gt;?"));
        assert!(!email.html.contains("<numbers>"));
        assert!(email.html.contains("mention emails turned on"));
    }

    #[test]
    fn long_comments_are_cut_in_the_email() {
        let long = "word ".repeat(100);
        let excerpt = comment_excerpt(&long);
        assert!(excerpt.chars().count() <= 281);
        assert!(excerpt.ends_with('…'));
        assert_eq!(comment_excerpt("  short  "), "short");
    }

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
        assert!(email.html.contains("This link expires in 60 minutes."));
    }

    #[test]
    fn both_parts_say_why_the_mail_was_sent() {
        let welcome = welcome("a@example.com", None, "https://sketchflow.online/dashboard");
        let reset = password_reset("a@example.com", None, "https://x.test/r", 60);
        for email in [&welcome, &reset] {
            assert!(email.html.contains("You received this email because"));
            assert!(email.text.contains("You received this email because"));
        }
    }
}

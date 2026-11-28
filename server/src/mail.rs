//! Листи ЛІЯ ID через Resend (https://resend.com). Без ключа RESEND_API_KEY пошта вимкнена:
//! акаунти не потребують підтвердження, а відновлення пароля недоступне.
use crate::{ApiErr, App, R};
use axum::http::StatusCode;
use serde_json::json;

pub fn enabled() -> bool {
    std::env::var("RESEND_API_KEY").is_ok_and(|k| !k.is_empty()) || log_only()
}

/// LIA_MAIL_LOG=1 — для тестів: лист друкується в лог замість надсилання.
fn log_only() -> bool {
    std::env::var("LIA_MAIL_LOG").is_ok()
}

fn from() -> String {
    std::env::var("LIA_MAIL_FROM").unwrap_or_else(|_| "ЛІЯ <noreply@lia.starnure.dev>".into())
}

fn esc(s: &str) -> String {
    s.replace('&', "&amp;").replace('<', "&lt;").replace('>', "&gt;")
}

/// Готує лист. None: надсилати не треба (лише лог або пошта вимкнена). Err: ліміт листів.
fn prepare(app: &App, to: &str, subject: &str, lines: &[String]) -> Result<Option<(String, serde_json::Value)>, ()> {
    if log_only() {
        eprintln!("MAIL to={to} subject={subject} | {}", lines.join(" | "));
        return Ok(None);
    }
    let Ok(key) = std::env::var("RESEND_API_KEY") else { return Ok(None) };
    // Стеля на адресу й на всіх разом: інакше листами можна засипати чужу скриньку або вичерпати квоту
    // поштового сервісу, і тоді ніхто не зареєструється й не відновить пароль.
    let day = std::time::Duration::from_secs(24 * 3600);
    let daily: u32 = std::env::var("LIA_MAIL_DAILY").ok().and_then(|v| v.parse().ok()).unwrap_or(90);
    if app.limit(format!("mailto:{to}"), 10, day).is_err() || app.limit("mailday".into(), daily, day).is_err() {
        eprintln!("пошта: ліміт листів, {subject} не надіслано");
        return Err(());
    }
    let text = lines.join("

");
    let html = format!(
        "<div style=\"font-family:Segoe UI,Arial,sans-serif;font-size:15px;line-height:1.5;color:#1b1f2a\">{}<p style=\"color:#8a93a5;font-size:12px\">Цей лист надіслала ЛІЯ, лаунчер Minecraft. Якщо це були не ви, змініть пароль у лаунчері.</p></div>",
        lines.iter().map(|l| format!("<p>{}</p>", esc(l))).collect::<String>()
    );
    Ok(Some((key, json!({ "from": from(), "to": [to], "subject": subject, "text": text, "html": html }))))
}

async fn deliver(http: reqwest::Client, key: String, body: serde_json::Value) -> bool {
    match http.post("https://api.resend.com/emails").bearer_auth(key).json(&body).send().await {
        Ok(r) if r.status().is_success() => true,
        Ok(r) => {
            eprintln!("пошта: HTTP {} {}", r.status(), r.text().await.unwrap_or_default());
            false
        }
        Err(e) => {
            eprintln!("пошта: {e}");
            false
        }
    }
}

/// Надсилає лист у фоні: відповідь API не чекає на поштовий сервіс.
pub fn send(app: &App, to: &str, subject: &str, lines: &[String]) {
    if let Ok(Some((key, body))) = prepare(app, to, subject, lines) {
        tokio::spawn(deliver(app.http.clone(), key, body));
    }
}

/// Лист з кодом підтвердження. Чекає, доки поштовий сервіс прийме лист: інакше людина чекала б код, якого не буде.
pub async fn code(app: &App, to: &str, subject: &str, intro: &str, code: &str) -> R<()> {
    let lines = [intro.to_string(), format!("Код: {code}"), "Код дійсний 15 хвилин. Нікому його не передавайте.".into()];
    let sent = match prepare(app, to, subject, &lines) {
        Ok(Some((key, body))) => deliver(app.http.clone(), key, body).await,
        Ok(None) => true,
        Err(()) => false,
    };
    if !sent {
        return Err(ApiErr(StatusCode::SERVICE_UNAVAILABLE, "MailFailed", "не вдалося надіслати лист, спробуйте пізніше".into()));
    }
    Ok(())
}

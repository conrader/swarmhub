//! The browser page a person sees after connecting an integration: one look for every provider.
use axum::{
    http::{HeaderName, HeaderValue},
    response::{Html, IntoResponse, Response},
};

const PAGE: &str = include_str!("../web/integration-result.html");
const GMAIL_LOGO: &str = r##"<path fill="#4285f4" d="M8 17L14 21L14 35L9.5 35L8 33.5Z"/><path fill="#34a853" d="M34 21L40 17L40 33.5L38.5 35L34 35Z"/><path fill="#ea4335" d="M14 13.5L24 21L34 13.5L34 21L24 28.5L14 21Z"/><path fill="#c5221f" d="M8 15L10 12.5L12.5 12.5L14 13.5L14 21L8 17Z"/><path fill="#fbbc04" d="M34 13.5L35.5 12.5L38 12.5L40 15L40 17L34 21Z"/>"##;
const DRIVE_LOGO: &str = r##"<path fill="#34a853" d="M17.8 10L24 20.5L17.7 31L6.2 31Z"/><path fill="#fbbc04" d="M17.8 10L30.2 10L41.8 31L30.3 31Z"/><path fill="#4285f4" d="M6.2 31L41.8 31L36.2 40L11.8 40Z"/><path fill="#188038" d="M17.8 10L30.2 10L24 20.5Z"/><path fill="#1a73e8" d="M6.2 31L17.7 31L11.8 40Z"/><path fill="#ea4335" d="M30.3 31L41.8 31L36.2 40Z"/>"##;
const CALENDAR_LOGO: &str = r##"<path fill="#1a73e8" d="M9 9L33 9L33 16L16 16L16 32L9 32Z"/><path fill="#4285f4" d="M33 9L39 9L39 32L32 32L32 16L33 16Z"/><path fill="#34a853" d="M16 32L32 32L32 39L16 39Z"/><path fill="#188038" d="M9 32L16 32L16 39L9 39Z"/><path fill="#fbbc04" d="M32 16L39 16L39 32L32 32Z"/><path fill="#ea4335" d="M32 32L39 32L32 39Z"/><path fill="none" stroke="#1a73e8" stroke-width="1.65" stroke-linecap="round" stroke-linejoin="round" d="M18.5 21Q22.5 18.5 23 22Q23.1 23.4 21 23.8Q23.5 24 23.4 25.9Q23.2 29.5 18.4 27.1M25.5 21.7L28 20L28 28"/>"##;

#[derive(Clone, Copy)]
pub(crate) enum Service {
    Gmail,
    Drive,
    Calendar,
    /// A shared sign-in link which no longer says which service it was for.
    Google,
}

impl Service {
    fn logo(self) -> String {
        let shapes = match self {
            Self::Gmail => GMAIL_LOGO,
            Self::Drive => DRIVE_LOGO,
            Self::Calendar => CALENDAR_LOGO,
            Self::Google => return String::new(),
        };
        format!(r#"<svg class="logo service" viewBox="0 0 48 48" aria-hidden="true">{shapes}</svg>"#)
    }
}

/// `account` is the address which was connected, when it is known.
pub(crate) fn connected(service: Service, title: &str, account: Option<&str>, next: &str) -> Response {
    let message = match account {
        Some(account) => format!("<strong>{}</strong> is now connected to SwarmHub.", escape(account)),
        None => "Your account is now connected to SwarmHub.".to_owned(),
    };
    page(service, "connected", r#"<path d="M3 8.5 6.5 12 13 4.5"/>"#, title, &message, next)
}

pub(crate) fn incomplete(service: Service, title: &str, reason: &str, next: &str) -> Response {
    page(service, "incomplete", r#"<path d="M8 2.5v7M8 13.2v.1"/>"#, title, &escape(reason), next)
}

fn page(service: Service, state: &str, mark: &str, title: &str, message: &str, next: &str) -> Response {
    // The message can hold text from outside, so it goes in last and is never searched again.
    let html = PAGE
        .replace("{{STATE}}", state)
        .replace("{{LOGO}}", &service.logo())
        .replace("{{MARK}}", mark)
        .replace("{{TITLE}}", &escape(title))
        .replace("{{NEXT}}", &escape(next))
        .replace("{{MESSAGE}}", message);
    let mut response = Html(html).into_response();
    for (name, value) in [
        ("cache-control", "no-store"),
        ("referrer-policy", "no-referrer"),
        ("content-security-policy", "default-src 'none'; style-src 'unsafe-inline'; base-uri 'none'; form-action 'none'; frame-ancestors 'none'"),
    ] {
        response.headers_mut().insert(HeaderName::from_static(name), HeaderValue::from_static(value));
    }
    response
}

fn escape(input: &str) -> String {
    let mut out = String::with_capacity(input.len());
    for ch in input.chars() {
        match ch {
            '&' => out.push_str("&amp;"),
            '<' => out.push_str("&lt;"),
            '>' => out.push_str("&gt;"),
            '"' => out.push_str("&quot;"),
            '\'' => out.push_str("&#39;"),
            _ => out.push(ch),
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    async fn html(response: Response) -> String {
        assert_eq!(response.status(), axum::http::StatusCode::OK);
        assert_eq!(response.headers()["cache-control"], "no-store");
        assert_eq!(response.headers()["referrer-policy"], "no-referrer");
        assert!(response.headers()["content-security-policy"].to_str().unwrap().starts_with("default-src 'none'"));
        let body = axum::body::to_bytes(response.into_body(), 64 * 1024).await.unwrap();
        String::from_utf8(body.to_vec()).unwrap()
    }

    #[tokio::test]
    async fn every_service_uses_the_same_complete_page() {
        for service in [Service::Gmail, Service::Drive, Service::Calendar, Service::Google] {
            for page in [
                html(connected(service, "Done", Some("a@example.com"), "Next.")).await,
                html(connected(service, "Done", None, "Next.")).await,
                html(incomplete(service, "Not done", "Reason.", "Next.")).await,
            ] {
                assert!(page.contains("prefers-color-scheme:dark") && page.contains(r#"name="viewport""#));
                assert!(!page.contains("{{"), "a placeholder was left in the page");
            }
        }
    }

    #[tokio::test]
    async fn text_from_outside_is_escaped_and_not_expanded() {
        let page = html(connected(Service::Gmail, "Done", Some("<script>{{NEXT}}</script>"), "Next.")).await;
        assert!(page.contains("&lt;script&gt;{{NEXT}}&lt;/script&gt;") && !page.contains("<script>"));
        let page = html(incomplete(Service::Drive, "Not done", "\"a\" & 'b'", "Next.")).await;
        assert!(page.contains("&quot;a&quot; &amp; &#39;b&#39;"));
    }
}

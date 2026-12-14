use regex::Regex;
use std::sync::LazyLock;

static UNSAFE_CHARS: LazyLock<Regex> = LazyLock::new(|| Regex::new(r#"[<>:"/\\|?*]"#).unwrap());

/// preamp's admin port authenticates by a trusted user header and rejects requests without one.
const PREAMP_ADMIN_USER: &str = "gain";

/// POST to preamp's `/admin/scan`, as gain's admin user.
pub fn preamp_scan(client: &reqwest::Client, url: &str) -> reqwest::RequestBuilder {
    client.post(url).header("Remote-User", PREAMP_ADMIN_USER)
}

pub fn clean_filename(name: &str) -> String {
    let cleaned = UNSAFE_CHARS.replace_all(name, "");
    cleaned.trim_matches(|c: char| c == '.' || c == ' ').to_string()
}

pub fn match_artist<'a>(name: &str, existing: &'a [String]) -> Option<&'a str> {
    let normalized = name.split_whitespace().collect::<Vec<_>>().join(" ").to_lowercase();
    existing.iter().find_map(|artist| {
        let a = artist.split_whitespace().collect::<Vec<_>>().join(" ").to_lowercase();
        if a == normalized { Some(artist.as_str()) } else { None }
    })
}

pub fn parse_duration(dur: &str) -> u64 {
    if let Some((m, s)) = dur.split_once(':') {
        let mins: u64 = m.parse().unwrap_or(0);
        let secs: u64 = s.parse().unwrap_or(0);
        mins * 60 + secs
    } else {
        0
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn preamp_scan_sends_the_admin_user_header() {
        let req = preamp_scan(&reqwest::Client::new(), "http://preamp:4534/admin/scan").build().unwrap();
        assert_eq!(req.method(), reqwest::Method::POST);
        assert_eq!(req.url().as_str(), "http://preamp:4534/admin/scan");
        assert_eq!(req.headers()["Remote-User"], PREAMP_ADMIN_USER);
    }
}

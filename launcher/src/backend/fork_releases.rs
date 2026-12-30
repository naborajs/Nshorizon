//! GitHub Releases discovery and checksum-verified download pinning for forks
//! (`REPO != "horizon-rust/horizon"`) that do not publish signed lists to
//! `dl.playhorizon.dev`.
use super::{compare_versions, get, get_bytes, is_game_tag, Links, Pinned, Release, REPO};
use std::io::Read;
use std::sync::Mutex;
use std::time::{Duration, Instant};

const CACHE_TTL: Duration = Duration::from_secs(5 * 60);

/// Active when running as a fork build without an explicit `HORIZON_DIST` override.
pub(super) fn active() -> bool {
    REPO != "horizon-rust/horizon" && std::env::var_os(crate::dist::DIST_VAR).is_none()
}

pub(super) fn asset_matches(name: &str, target: &str) -> bool {
    if name == target {
        return true;
    }
    if let Some(rest) = target.strip_prefix("horizon-") {
        if name == format!("nshorizon-{rest}") {
            return true;
        }
    }
    if let Some(rest) = name.strip_prefix("horizon-") {
        if target == format!("nshorizon-{rest}") {
            return true;
        }
    }
    false
}

fn releases_api_url() -> String {
    format!("https://api.github.com/repos/{REPO}/releases?per_page=100")
}

fn release_download_base() -> String {
    format!("https://github.com/{REPO}/releases/download/{{tag}}/{{file}}")
}

fn fetch_json(fresh: bool) -> Result<serde_json::Value, String> {
    static CACHE: Mutex<Option<(Instant, serde_json::Value)>> = Mutex::new(None);
    if !fresh {
        if let Some((at, value)) = CACHE.lock().unwrap_or_else(|e| e.into_inner()).as_ref() {
            if at.elapsed() < CACHE_TTL {
                return Ok(value.clone());
            }
        }
    }
    let url = releases_api_url();
    let mut body = String::new();
    get(&url)?
        .into_reader()
        .read_to_string(&mut body)
        .map_err(|e| format!("Could not read GitHub releases response: {e}"))?;
    let json: serde_json::Value =
        serde_json::from_str(&body).map_err(|e| format!("Invalid GitHub releases JSON: {e}"))?;
    *CACHE.lock().unwrap_or_else(|e| e.into_inner()) = Some((Instant::now(), json.clone()));
    Ok(json)
}

fn split_published_at(raw: &str) -> (String, String) {
    if let Some((date, rest)) = raw.split_once('T') {
        let time = rest.get(..5).unwrap_or("").to_owned();
        (date.to_owned(), time)
    } else {
        (raw.to_owned(), String::new())
    }
}

pub(super) fn parse_game_releases(
    list: &serde_json::Value,
    asset: Option<&str>,
    fallback: Option<&str>,
) -> Vec<Release> {
    let mut out = Vec::new();
    for r in list.as_array().into_iter().flatten() {
        if r["draft"].as_bool().unwrap_or(false) {
            continue;
        }
        let tag = r["tag_name"].as_str().unwrap_or_default();
        if !is_game_tag(tag) || crate::browser::safe_name(tag).is_none() {
            continue;
        }
        let assets = r["assets"].as_array().into_iter().flatten();
        let find = |target: &str| {
            assets.clone().find_map(|a| {
                let name = a["name"].as_str()?;
                if !asset_matches(name, target) {
                    return None;
                }
                let size = a["size"].as_u64()?;
                let url = horizon_release_sign::dist::fill(&release_download_base(), tag, name);
                Some((url, size))
            })
        };
        let found = asset.and_then(find).or_else(|| fallback.and_then(find));
        let (date, time) = split_published_at(r["published_at"].as_str().unwrap_or_default());
        let body = r["body"].as_str().unwrap_or_default().replace("\r\n", "\n");
        let name = r["name"].as_str().unwrap_or(tag).to_owned();
        out.push(Release {
            tag: tag.to_owned(),
            name,
            body,
            date,
            time,
            asset: found,
            withdrawn: false,
            prerelease: r["prerelease"].as_bool().unwrap_or(false),
            nightly: None,
            minecraft: None,
        });
    }
    out.sort_by(|a, b| compare_versions(&b.tag, &a.tag));
    out
}

pub(super) fn game_releases(fresh: bool) -> Result<(Vec<Release>, Links), String> {
    let list = fetch_json(fresh)?;
    let settings = super::Settings::load();
    let assets = super::game_assets_for(
        std::env::consts::OS,
        super::native_windows_architecture(),
        std::env::consts::ARCH,
        settings.game_architecture,
    );
    let (asset, fallback) = assets.map_or((super::ASSET, super::GAME_FALLBACK), |(a, f)| {
        (Some(a), f)
    });
    Ok((parse_game_releases(&list, asset, fallback), Links::default()))
}

fn find_sums_digest(sums_text: &str, name: &str) -> Result<String, String> {
    for line in sums_text.lines() {
        let trimmed = line.trim();
        if trimmed.is_empty() || trimmed.starts_with('#') {
            continue;
        }
        let mut parts = trimmed.split_whitespace();
        let Some(hash) = parts.next() else { continue };
        let Some(file) = parts.next() else { continue };
        let file = file.trim_start_matches('*');
        if (file == name || asset_matches(file, name))
            && hash.len() == 64
            && hash.bytes().all(|b| b.is_ascii_hexdigit())
        {
            return Ok(hash.to_ascii_lowercase());
        }
    }
    Err(format!("SHA256SUMS has no entry for {name}."))
}

pub(super) fn pinned_game_asset(
    tag: &str,
    asset: Option<&str>,
    fallback: Option<&str>,
) -> Result<Pinned, String> {
    let list = fetch_json(false)?;
    let release = list
        .as_array()
        .into_iter()
        .flatten()
        .find(|r| r["tag_name"].as_str() == Some(tag))
        .ok_or_else(|| format!("{tag} was not found on {REPO} releases."))?;
    let assets = release["assets"].as_array().into_iter().flatten();
    let find = |target: &str| {
        assets.clone().find_map(|a| {
            let name = a["name"].as_str()?;
            asset_matches(name, target).then(|| (name.to_owned(), a["size"].as_u64()))
        })
    };
    let (name, size) = asset
        .and_then(find)
        .or_else(|| fallback.and_then(find))
        .ok_or_else(|| {
            crate::i18n::trf(
                "{tag} has no build for the selected game architecture.",
                &[("tag", tag)],
            )
            .to_string()
        })?;
    let base = release_download_base();
    let sums_name = assets
        .clone()
        .find_map(|a| {
            let n = a["name"].as_str()?;
            matches!(n, "SHA256SUMS.txt" | "SHA256SUMS").then_some(n)
        })
        .ok_or_else(|| format!("{tag} has no SHA256SUMS.txt file on {REPO}."))?;
    let sums_url = horizon_release_sign::dist::fill(&base, tag, sums_name);
    let sums_bytes = get_bytes(&sums_url)?;
    let sums_text = String::from_utf8_lossy(&sums_bytes);
    let sha256 = find_sums_digest(&sums_text, &name)?;
    Ok(Pinned {
        bases: vec![base],
        tag: tag.to_owned(),
        name,
        sha256,
        size,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn matches_horizon_and_nshorizon_asset_prefixes() {
        assert!(asset_matches(
            "horizon-windows-x64.zip",
            "horizon-windows-x64.zip"
        ));
        assert!(asset_matches(
            "nshorizon-windows-x64.zip",
            "horizon-windows-x64.zip"
        ));
        assert!(asset_matches(
            "horizon-windows-x64.zip",
            "nshorizon-windows-x64.zip"
        ));
        assert!(!asset_matches(
            "nshorizon-launcher-windows-x64.zip",
            "horizon-windows-x64.zip"
        ));
    }

    #[test]
    fn parses_github_release_list_and_prefers_matching_game_asset() {
        let list = serde_json::json!([
            {
                "tag_name": "v1.1.0",
                "name": "Nshorizon v1.1.0",
                "body": "Notes\r\nhere",
                "published_at": "2026-12-30T14:20:00Z",
                "draft": false,
                "prerelease": false,
                "assets": [
                    {"name": "nshorizon-launcher-setup.exe", "size": 100},
                    {"name": "horizon-windows-x64.zip", "size": 200}
                ]
            },
            {
                "tag_name": "1.0.0",
                "name": "Nshorizon v1.0.0",
                "published_at": "2026-11-21T14:55:00Z",
                "draft": false,
                "prerelease": false,
                "assets": [
                    {"name": "nshorizon-launcher-setup.exe", "size": 90}
                ]
            },
            {
                "tag_name": "v9.9.9",
                "draft": true,
                "assets": []
            }
        ]);
        let parsed = parse_game_releases(&list, Some("horizon-windows-x64.zip"), None);
        assert_eq!(parsed.len(), 2);
        assert_eq!(parsed[0].tag, "v1.1.0");
        assert_eq!(parsed[0].date, "2026-12-30");
        assert_eq!(parsed[0].time, "14:20");
        assert_eq!(parsed[0].body, "Notes\nhere");
        assert_eq!(
            parsed[0].asset.as_ref().map(|(u, s)| (u.as_str(), *s)),
            Some((
                "https://github.com/naborajs/Nshorizon/releases/download/v1.1.0/horizon-windows-x64.zip",
                200
            ))
        );
        assert_eq!(parsed[1].tag, "1.0.0");
        assert!(parsed[1].asset.is_none());
    }

    #[test]
    fn finds_sha256_digest_for_exact_or_prefixed_asset() {
        let hex = "0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef";
        let sums = format!("{hex}  nshorizon-windows-x64.zip\n");
        assert_eq!(
            find_sums_digest(&sums, "horizon-windows-x64.zip").unwrap(),
            hex
        );
        assert!(find_sums_digest(&sums, "horizon-linux-x86_64.tar.gz").is_err());
    }
}

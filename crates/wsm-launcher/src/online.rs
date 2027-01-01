//! ipsw.me supplies metadata only. Downloads stay on the allowlisted Apple CDN.
use crate::{Result, storage};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::{
    collections::{HashMap, HashSet},
    fs,
    path::Path,
    sync::LazyLock,
};

#[derive(Clone, Debug, Deserialize, Serialize, PartialEq, Eq)]
pub struct Release {
    pub device: String,
    pub board: String,
    pub version: String,
    pub build: String,
    pub size: u64,
    pub sha256: String,
    pub url: String,
}

#[derive(Deserialize)]
struct Reference {
    model: String,
    #[serde(flatten)]
    release: Release,
}

// These records identify local files offline. The online list is independent.
static REFERENCES: LazyLock<Vec<Reference>> = LazyLock::new(|| {
    serde_json::from_str(include_str!("tested-ipsw.json")).expect("invalid bundled IPSW metadata")
});

#[derive(Clone, Debug, Serialize)]
pub struct Model {
    pub model: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub variant: Option<String>,
}

fn mac(id: &str) -> bool {
    let Some((family, number)) = id.split_once(',') else {
        return false;
    };
    let prefix = family.trim_end_matches(|c: char| c.is_ascii_digit());
    matches!(
        prefix,
        "MacBookAir"
            | "MacBookPro"
            | "Macmini"
            | "MacPro"
            | "iMac"
            | "Mac"
            | "MacBook"
            | "MacStudio"
    ) && id.len() < 40
        && prefix != family
        && !number.is_empty()
        && number.bytes().all(|b| b.is_ascii_digit())
}

pub fn valid_board(s: &str) -> bool {
    s.len() >= 4
        && s.len() <= 24
        && s.ends_with("ap")
        && s.bytes().all(|c| c.is_ascii_alphanumeric())
}
fn token(s: &str) -> bool {
    !s.is_empty() && s.len() <= 32 && s.bytes().all(|c| c.is_ascii_alphanumeric())
}

// firmware::matches requires both System and App Cryptex volumes.
fn supports_cryptex(version: &str) -> bool {
    let major = version.split('.').next().unwrap_or_default();
    version.len() <= 32
        && major.parse::<u32>().is_ok_and(|n| n >= 13)
        && version
            .split('.')
            .all(|s| !s.is_empty() && s.bytes().all(|b| b.is_ascii_digit()))
}

fn apple_url(url: &str) -> bool {
    url.len() < 8192
        && url.starts_with("https://updates.cdn-apple.com/")
        && url.ends_with(".ipsw")
        && url
            .bytes()
            .all(|c| c.is_ascii_graphic() && !matches!(c, b'\\' | b'#'))
}
fn text<'a>(v: &'a Value, k: &str) -> &'a str {
    v[k].as_str().unwrap_or("")
}

fn parse(raw: &Value, device: Option<&str>) -> Result<Vec<Value>> {
    let mut seen = HashSet::new();
    let mut rows = Vec::new();
    if let Some(id) = device {
        let board = text(raw, "boardconfig").to_ascii_lowercase();
        if !mac(id) || text(raw, "identifier") != id || !valid_board(&board) {
            return Err("catalog_invalid");
        }
        for item in raw["firmwares"].as_array().ok_or("catalog_invalid")? {
            let version = text(item, "version");
            let build = text(item, "buildid");
            let sha = text(item, "sha256sum").to_ascii_lowercase();
            let size = item["filesize"].as_u64().unwrap_or(0);
            let url = text(item, "url");
            if text(item, "identifier") != id
                || !token(build)
                || !supports_cryptex(version)
                || !(1..=512u64 << 30).contains(&size)
                || sha.len() != 64
                || !sha.bytes().all(|b| b.is_ascii_hexdigit())
                || !apple_url(url)
                || !seen.insert(build)
            {
                continue;
            }
            rows.push(json!(Release {
                device: id.into(),
                board: board.clone(),
                version: version.into(),
                build: build.into(),
                size,
                sha256: sha,
                url: url.into(),
            }));
        }
    } else {
        for item in raw.as_array().ok_or("catalog_invalid")? {
            let id = text(item, "identifier");
            let name = text(item, "name");
            let board = text(item, "boardconfig").to_ascii_lowercase();
            if mac(id)
                && valid_board(&board)
                && !name.is_empty()
                && name.len() <= 160
                && seen.insert(id)
            {
                rows.push(json!({"device":id,"board":board,"model":name}));
            }
        }
        rows.sort_by(|a, b| text(a, "model").cmp(text(b, "model")));
        for group in rows.chunk_by_mut(|a, b| a["model"] == b["model"]) {
            if group.len() > 1 {
                for row in group {
                    row["variant"] = row["device"].clone();
                }
            }
        }
    }
    if rows.is_empty() {
        return Err("catalog_empty");
    }
    Ok(rows)
}

fn cached(root: &Path, device: Option<&str>) -> Result<Vec<Value>> {
    let file = root
        .join("IpswCatalog")
        .join(format!("{}.json", device.unwrap_or("devices")));
    let data = fs::read(file).map_err(|_| "catalog_network")?;
    parse(
        &serde_json::from_slice(&data).map_err(|_| "catalog_invalid")?,
        device,
    )
}

// Local firmware remains usable even if the online directory is unavailable.
pub fn cached_models(root: &Path) -> HashMap<String, Model> {
    let mut models = HashMap::new();
    for reference in REFERENCES.iter() {
        models.insert(
            reference.release.board.clone(),
            Model {
                model: reference.model.clone(),
                variant: None,
            },
        );
    }
    for row in cached(root, None).unwrap_or_default() {
        models.insert(
            text(&row, "board").to_owned(),
            Model {
                model: text(&row, "model").to_owned(),
                variant: row["variant"].as_str().map(str::to_owned),
            },
        );
    }
    models
}

// This runs in the short-lived store process, outside library.lock. Retain the
// last valid response for offline retries; never publish a malformed response.
pub fn list(root: &Path, device: Option<&str>) -> Result<Value> {
    let path = match device {
        Some(id) if mac(id) => format!("/v4/device/{id}?type=ipsw"),
        Some(_) => return Err("invalid_request"),
        None => "/v4/devices?type=ipsw".to_string(),
    };
    let result = fetch(&path).or_else(|_| fetch(&path)).and_then(|raw| {
        let rows = parse(&raw, device)?;
        let dir = root.join("IpswCatalog");
        fs::create_dir_all(&dir).map_err(|_| "library_error")?;
        storage::save(
            &dir.join(format!("{}.json", device.unwrap_or("devices"))),
            &raw,
        )?;
        Ok(rows)
    });
    match result {
        Ok(rows) => Ok(json!({"ok":true,"cached":false,"items":rows})),
        Err(e) => Ok(json!({"ok":true,"cached":true,"items":cached(root,device).map_err(|_|e)?})),
    }
}

// Never take a caller's path components, digest or size as the verification
// authority. Match a bundled or previously fetched record, even on resume.
pub fn resolve(root: &Path, selected: &Release) -> Result<Release> {
    if !mac(&selected.device) {
        return Err("unverified_source");
    }
    if REFERENCES.iter().any(|r| &r.release == selected) {
        return Ok(selected.clone());
    }
    let rows = cached(root, Some(&selected.device)).map_err(|_| "unverified_source")?;
    let found = release(&rows, &selected.version, &selected.build, selected.size)
        .ok_or("unverified_source")?;
    if &found != selected {
        return Err("unverified_source");
    }
    Ok(found)
}

fn release(rows: &[Value], version: &str, build: &str, size: u64) -> Option<Release> {
    rows.iter()
        .find(|r| r["version"] == version && r["build"] == build && r["size"] == size)
        .and_then(|r| serde_json::from_value(r.clone()).ok())
}

pub fn local(root: &Path, ipsw: &Path, lookup: bool) -> Result<Release> {
    let mut archive = wsm_fwprep::ipsw::IpswArchive::open(ipsw).map_err(|_| "invalid_ipsw")?;
    let raw = archive
        .read_entry_bytes("BuildManifest.plist")
        .map_err(|_| "invalid_ipsw")?;
    let manifest =
        plist::Value::from_reader(std::io::Cursor::new(raw)).map_err(|_| "invalid_ipsw")?;
    let size = ipsw.metadata().map_err(|_| "invalid_ipsw")?.len();
    local_release(root, &manifest, size, lookup)
}

fn local_release(root: &Path, manifest: &plist::Value, size: u64, lookup: bool) -> Result<Release> {
    let dict = manifest.as_dictionary().ok_or("invalid_ipsw")?;
    let version = dict
        .get("ProductVersion")
        .and_then(plist::Value::as_string)
        .ok_or("invalid_ipsw")?;
    let build = dict
        .get("ProductBuildVersion")
        .and_then(plist::Value::as_string)
        .ok_or("invalid_ipsw")?;
    if !supports_cryptex(version) {
        return Err("invalid_ipsw");
    }
    let ids = dict
        .get("SupportedProductTypes")
        .and_then(plist::Value::as_array)
        .ok_or("invalid_ipsw")?;
    let candidates: Vec<_> = ids
        .iter()
        .filter_map(plist::Value::as_string)
        .filter(|id| mac(id))
        .take(128)
        .collect();
    let first = *candidates.first().ok_or("invalid_ipsw")?;
    // UniversalMac lists many devices. A previously browsed model must not
    // change the board selected for a locally recognized firmware file.
    for reference in REFERENCES.iter() {
        let r = &reference.release;
        if r.version == version
            && r.build == build
            && r.size == size
            && candidates.contains(&r.device.as_str())
        {
            return Ok(r.clone());
        }
    }
    for device in candidates {
        if let Ok(rows) = cached(root, Some(device))
            && let Some(r) = release(&rows, version, build, size)
        {
            return Ok(r);
        }
    }
    if lookup {
        let records = list(root, Some(first))?;
        if let Some(r) = release(records["items"].as_array().unwrap(), version, build, size) {
            return Ok(r);
        }
    }
    Err("unverified_source")
}

#[cfg(not(windows))]
fn fetch(_: &str) -> Result<Value> {
    Err("catalog_network")
}

#[cfg(windows)]
fn fetch(path: &str) -> Result<Value> {
    use std::{
        ffi::c_void,
        ptr::{null, null_mut},
    };
    use windows_sys::{Win32::Networking::WinHttp::*, core::w};
    struct Http(*mut c_void);
    impl Drop for Http {
        fn drop(&mut self) {
            unsafe {
                WinHttpCloseHandle(self.0);
            }
        }
    }
    fn handle(h: *mut c_void) -> Result<Http> {
        if h.is_null() {
            Err("catalog_network")
        } else {
            Ok(Http(h))
        }
    }
    let path: Vec<u16> = path.encode_utf16().chain([0]).collect();
    // Fixed HTTPS authority, no redirects or credentials, bounded JSON body.
    unsafe {
        let session = handle(WinHttpOpen(
            w!("WSM/1.0"),
            WINHTTP_ACCESS_TYPE_AUTOMATIC_PROXY,
            null(),
            null(),
            0,
        ))?;
        if WinHttpSetTimeouts(session.0, 6000, 6000, 10000, 12000) == 0 {
            return Err("catalog_network");
        }
        let connection = handle(WinHttpConnect(session.0, w!("api.ipsw.me"), 443, 0))?;
        let request = handle(WinHttpOpenRequest(
            connection.0,
            w!("GET"),
            path.as_ptr(),
            null(),
            null(),
            null(),
            WINHTTP_FLAG_SECURE,
        ))?;
        let flags =
            WINHTTP_DISABLE_AUTHENTICATION | WINHTTP_DISABLE_REDIRECTS | WINHTTP_DISABLE_COOKIES;
        let mut status = 0u32;
        let mut size = 4;
        if WinHttpSetOption(
            request.0,
            WINHTTP_OPTION_DISABLE_FEATURE,
            (&raw const flags).cast(),
            4,
        ) == 0
            || WinHttpSendRequest(request.0, null(), 0, null(), 0, 0, 0) == 0
            || WinHttpReceiveResponse(request.0, null_mut()) == 0
            || WinHttpQueryHeaders(
                request.0,
                WINHTTP_QUERY_STATUS_CODE | WINHTTP_QUERY_FLAG_NUMBER,
                null(),
                (&raw mut status).cast(),
                &mut size,
                null_mut(),
            ) == 0
            || status != 200
        {
            return Err("catalog_network");
        }
        let mut buffer = [0u8; 16384];
        let mut body = Vec::new();
        loop {
            let mut n = 0;
            if WinHttpReadData(
                request.0,
                buffer.as_mut_ptr().cast(),
                buffer.len() as u32,
                &mut n,
            ) == 0
            {
                return Err("catalog_network");
            }
            if n == 0 {
                break;
            }
            if body.len() + n as usize > 4 << 20 {
                return Err("catalog_invalid");
            }
            body.extend_from_slice(&buffer[..n as usize]);
        }
        serde_json::from_slice(&body).map_err(|_| "catalog_invalid")
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn offline_reference_selects_the_tested_board_even_with_another_cached_model() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path();
        let manifest = plist::plist!({
            "ProductVersion": "27.3", "ProductBuildVersion": "26C62",
            "SupportedProductTypes": ["Mac13,1", "MacBookAir10,1"],
        });
        let size = 25_967_679_363;
        let tested = local_release(root, &manifest, size, false).unwrap();
        assert_eq!(tested.device, "MacBookAir10,1");
        assert_eq!(tested.board, "j313ap");
        assert_eq!(resolve(root, &tested).unwrap(), tested);
        assert!(local_release(root, &manifest, size - 1, false).is_err());
        let mut changed = tested.clone();
        changed.sha256 = "b".repeat(64);
        assert!(resolve(root, &changed).is_err());

        let dir = root.join("IpswCatalog");
        fs::create_dir(&dir).unwrap();
        let raw = json!({"identifier":"Mac13,1","boardconfig":"J375cAP","firmwares":[
            {"identifier":"Mac13,1","version":"27.3","buildid":"26C62","filesize":size,
             "url":tested.url,"sha256sum":tested.sha256}
        ]});
        storage::save(&dir.join("Mac13,1.json"), &raw).unwrap();
        assert_eq!(local_release(root, &manifest, size, false).unwrap(), tested);
        let other = plist::plist!({
            "ProductVersion": "27.3", "ProductBuildVersion": "26C62",
            "SupportedProductTypes": ["Mac13,1"],
        });
        let cached = local_release(root, &other, size, false).unwrap();
        assert_eq!(cached.board, "j375cap");
        assert_eq!(resolve(root, &cached).unwrap(), cached);
    }

    #[test]
    fn only_duplicate_model_names_get_a_variant() {
        let rows = parse(
            &json!([
                {"identifier":"Mac15,14","name":"Mac Studio (2025)","boardconfig":"J575dAP"},
                {"identifier":"Mac13,1","name":"Mac Studio (M1 Max)","boardconfig":"J375cAP"},
                {"identifier":"Mac16,9","name":"Mac Studio (2025)","boardconfig":"J575cAP"}
            ]),
            None,
        )
        .unwrap();
        assert_eq!(rows.len(), 3);
        for row in rows {
            if row["model"] == "Mac Studio (2025)" {
                assert_eq!(row["variant"], row["device"]);
            } else {
                assert_eq!(row["model"], "Mac Studio (M1 Max)");
                assert!(row.get("variant").is_none());
            }
        }
    }

    #[test]
    fn excludes_pre_cryptex_builds_regardless_of_signing_status() {
        let item = |version: &str, build: &str, signed: bool| {
            json!({
                "identifier":"Mac13,1","version":version,"buildid":build,"filesize":8000,
                "url":"https://updates.cdn-apple.com/UniversalMac.ipsw","sha256sum":"b".repeat(64),
                "signed":signed
            })
        };
        let raw = json!({"identifier":"Mac13,1","boardconfig":"J375cAP","firmwares":[
            item("11.6", "20G165", true), item("12.6", "21G115", true),
            item("13.6", "22G120", false), item("27.3.1", "26C91", true)
        ]});
        let rows = parse(&raw, Some("Mac13,1")).unwrap();
        assert_eq!(rows.len(), 2);
        assert_eq!(rows[0]["version"], "13.6");
        assert_eq!(rows[1]["version"], "27.3.1");
        assert!(rows.iter().all(|row| row.get("signed").is_none()));
    }

    #[test]
    fn filters_devices_and_rejects_untrusted_download_metadata() {
        let rows = parse(
            &json!([
                {"identifier":"Mac13,1","name":"Studio","boardconfig":"J375cAP"},
                {"identifier":"iPhone18,2","name":"Phone","boardconfig":"D84AP"},
                {"identifier":"Mac13,1","name":"Duplicate","boardconfig":"J375cAP"}
            ]),
            None,
        )
        .unwrap();
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0]["board"], "j375cap");
        assert_eq!(rows[0]["model"], "Studio");
        assert!(rows[0].get("variant").is_none());
        assert!(!mac("Mac13,1/../file"));
        let mut raw = json!({"identifier":"Mac13,1","boardconfig":"J375cAP","firmwares":[
          {"identifier":"Mac13,1","version":"28.4","buildid":"27C1","filesize":8000,
          "url":"https://updates.cdn-apple.com/UniversalMac.ipsw","sha256sum":"b".repeat(64),"signed":false}]});
        let release = parse(&raw, Some("Mac13,1")).unwrap();
        assert_eq!(release[0]["version"], "28.4");
        assert!(parse(&raw, Some("Mac13,2")).is_err());
        let tmp = tempfile::tempdir().unwrap();
        let dir = tmp.path().join("IpswCatalog");
        fs::create_dir(&dir).unwrap();
        storage::save(&dir.join("Mac13,1.json"), &raw).unwrap();
        let mut r: Release = serde_json::from_value(release[0].clone()).unwrap();
        assert_eq!(resolve(tmp.path(), &r).unwrap(), r);
        r.board = "j313ap".into();
        assert!(resolve(tmp.path(), &r).is_err());
        for (key, invalid) in [
            (
                "url",
                json!("https://updates.cdn-apple.com.example.org/a.ipsw"),
            ),
            ("sha256sum", json!("abc")),
            ("filesize", json!(0)),
            ("version", json!("+13.1")),
            ("version", json!("13..1")),
            ("buildid", json!("../folder")),
        ] {
            let original = raw["firmwares"][0][key].take();
            raw["firmwares"][0][key] = invalid;
            assert!(parse(&raw, Some("Mac13,1")).is_err());
            raw["firmwares"][0][key] = original;
        }
    }
}

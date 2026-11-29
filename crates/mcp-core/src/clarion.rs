use std::path::{Path, PathBuf};

use anyhow::{bail, Context, Result};
use serde::Serialize;
use serde_json::{json, Value};
use sha2::{Digest, Sha256};

use crate::retry::Retry;

pub const SHA256_HEADER: &str = "x-aetelier-sha256";
pub const CLARION_REPO: &str = "https://github.com/aetelierxyz/aetelier-clarion";
pub const CLARION_TAG: &str = "v0.1.0";
const FILE_NAME_MAX_LEN: usize = 128;

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct DownloadedFile {
    pub filename: String,
    pub sha256: String,
    pub bytes: usize,
    pub path: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct Download {
    pub record_id: String,
    pub dir: String,
    pub files: Vec<DownloadedFile>,
    pub withheld: Vec<String>,
    pub verify: Vec<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct RemoteFile {
    pub filename: String,
    pub sha256: String,
    pub url: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct RemoteDownload {
    pub record_id: String,
    pub files: Vec<RemoteFile>,
    pub withheld: Vec<String>,
    pub fetch: Vec<String>,
    pub verify: Vec<String>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Planned {
    pub release: Vec<(String, String)>,
    pub withheld: Vec<String>,
    pub program_id: String,
    pub window_id: u64,
    pub cluster: String,
}

#[derive(Clone)]
pub struct ClarionClient {
    base: String,
    token: String,
    http: reqwest::Client,
    retry: Retry,
}

pub fn is_uuid(id: &str) -> bool {
    id.len() == 36
        && id.bytes().enumerate().all(|(index, byte)| match index {
            8 | 13 | 18 | 23 => byte == b'-',
            _ => byte.is_ascii_hexdigit(),
        })
}

pub fn is_file_name(name: &str) -> bool {
    !name.is_empty()
        && name.len() <= FILE_NAME_MAX_LEN
        && !name.starts_with('.')
        && name
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'_' | b'.' | b'-'))
}

pub fn is_trace_id(id: &str) -> bool {
    !id.is_empty()
        && id.len() <= 64
        && id
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'_' | b'-'))
}

pub fn sha256_hex(bytes: &[u8]) -> String {
    format!("{:x}", Sha256::digest(bytes))
}

fn checked_uuid<'a>(what: &str, id: &'a str) -> Result<&'a str> {
    if !is_uuid(id) {
        bail!("invalid {what} {id:?}: expected a UUID");
    }
    Ok(id)
}

pub fn rpc_url(cluster: &str) -> Result<&'static str> {
    match cluster {
        "devnet" => Ok("https://api.devnet.solana.com"),
        "testnet" => Ok("https://api.testnet.solana.com"),
        "mainnet-beta" | "mainnet" => Ok("https://api.mainnet-beta.solana.com"),
        other => bail!("unknown cluster {other:?}"),
    }
}

pub fn plan(record: &Value) -> Result<Planned> {
    let text = |key: &str| {
        record[key]
            .as_str()
            .map(str::to_owned)
            .with_context(|| format!("record has no {key}"))
    };
    if record["bound_at"].is_null() {
        bail!("record is not bound yet");
    }
    let mut release = Vec::new();
    let mut withheld = Vec::new();
    for file in record["files"].as_array().context("record has no files")? {
        let name = file["filename"].as_str().context("file without a name")?;
        if !is_file_name(name) {
            bail!("record lists an unsafe file name {name:?}");
        }
        if file["withheld"].as_bool().unwrap_or(true) {
            withheld.push(name.to_owned());
            continue;
        }
        let sha256 = file["sha256"].as_str().context("file without a sha256")?;
        release.push((name.to_owned(), sha256.to_owned()));
    }
    Ok(Planned {
        release,
        withheld,
        program_id: text("program_id")?,
        window_id: record["window_id"]
            .as_u64()
            .context("record has no window_id")?,
        cluster: text("cluster")?,
    })
}

pub fn shell_word(text: &str) -> String {
    let plain = !text.is_empty()
        && text.bytes().all(|byte| {
            byte.is_ascii_alphanumeric() || matches!(byte, b'_' | b'.' | b'/' | b'-' | b':')
        });
    if plain {
        text.to_owned()
    } else {
        format!("'{}'", text.replace('\'', r"'\''"))
    }
}

pub fn verify_commands(planned: &Planned, dir: &Path) -> Result<Vec<String>> {
    let rpc = rpc_url(&planned.cluster)?;
    let word = |path: &Path| shell_word(&path.display().to_string());
    let checkout = dir
        .parent()
        .unwrap_or(dir)
        .join(format!("aetelier-clarion-{CLARION_TAG}"));
    let release = checkout.join("target").join("release");
    let window = PathBuf::from(format!("{}.window.json", dir.display()));
    Ok(vec![
        format!(
            "test -d {checkout} || git clone --quiet --depth 1 --branch {CLARION_TAG} {CLARION_REPO} {checkout}",
            checkout = word(&checkout)
        ),
        format!(
            "(cd {} && cargo build --release --locked --workspace --target-dir target)",
            word(&checkout)
        ),
        format!(
            "{} --rpc-url {rpc} --program-id {} show --window-id {} > {}",
            word(&release.join("clarion-admin")),
            shell_word(&planned.program_id),
            planned.window_id,
            word(&window)
        ),
        format!(
            "{} verify --attestation {} --window {} --artifacts {} --formulae-dir {}",
            word(&release.join("clarion-formulae")),
            word(&dir.join("attestation.json")),
            word(&window),
            word(dir),
            word(&checkout.join("formulae"))
        ),
    ])
}

pub fn write_checked(
    dir: &Path,
    name: &str,
    expected: &str,
    bytes: &[u8],
) -> Result<DownloadedFile> {
    if !is_file_name(name) {
        bail!("unsafe file name {name:?}");
    }
    let actual = sha256_hex(bytes);
    if actual != expected {
        bail!("{name}: sha256 {actual} differs from the listed {expected}");
    }
    let path = dir.join(name);
    std::fs::write(&path, bytes).with_context(|| format!("write {}", path.display()))?;
    Ok(DownloadedFile {
        filename: name.to_owned(),
        sha256: actual,
        bytes: bytes.len(),
        path: path.display().to_string(),
    })
}

pub fn remote_download(
    record_id: &str,
    planned: &Planned,
    public_url: &str,
) -> Result<RemoteDownload> {
    let id = checked_uuid("record_id", record_id)?;
    let base = public_url.trim_end_matches('/');
    let dir = Path::new(id);
    let mut files = Vec::with_capacity(planned.release.len());
    let mut fetch = vec![format!("mkdir -p {}", shell_word(id))];
    for (name, sha256) in &planned.release {
        if !is_file_name(name) {
            bail!("unsafe file name {name:?}");
        }
        let url = format!("{base}/api/clarion/records/{id}/files/{name}");
        let path = shell_word(&dir.join(name).display().to_string());
        fetch.push(format!(
            "curl -fsSL -H \"Authorization: Bearer $AETELIER_API_KEY\" -o {path} {}",
            shell_word(&url)
        ));
        fetch.push(format!(
            "test \"$( (sha256sum {path} 2>/dev/null || shasum -a 256 {path}) | cut -d' ' -f1)\" = {}",
            shell_word(sha256)
        ));
        files.push(RemoteFile {
            filename: name.clone(),
            sha256: sha256.clone(),
            url,
        });
    }
    Ok(RemoteDownload {
        record_id: id.to_owned(),
        verify: verify_commands(planned, dir)?,
        withheld: planned.withheld.clone(),
        files,
        fetch,
    })
}

impl ClarionClient {
    pub fn with_token(&self, token: &str) -> Self {
        Self {
            token: token.to_string(),
            ..self.clone()
        }
    }

    pub async fn download_plan(&self, record_id: &str, public_url: &str) -> Result<RemoteDownload> {
        let id = checked_uuid("record_id", record_id)?;
        let record = self.record(id).await?;
        remote_download(id, &plan(&record)?, public_url)
    }

    pub fn new(base: &str, token: &str) -> Self {
        let http = reqwest::Client::builder()
            .timeout(std::time::Duration::from_secs(30))
            .build()
            .unwrap_or_else(|_| reqwest::Client::new());
        Self {
            base: base.trim_end_matches('/').to_string(),
            token: token.to_string(),
            http,
            retry: Retry::from_env(),
        }
    }

    fn url(&self, path: &str) -> String {
        format!("{}/api/clarion{}", self.base, path)
    }

    async fn send(
        &self,
        req: reqwest::RequestBuilder,
        idempotent: bool,
    ) -> Result<reqwest::Response> {
        let req = req.bearer_auth(&self.token);
        let resp = if idempotent {
            self.retry.idempotent(req).await
        } else {
            self.retry.mutating(req).await
        }
        .context("clarion request")?;
        let status = resp.status();
        if !status.is_success() {
            let text = resp.text().await.unwrap_or_default();
            return Err(
                crate::error::BackendError::from_body("clarion", status.as_u16(), &text).into(),
            );
        }
        Ok(resp)
    }

    async fn json(&self, req: reqwest::RequestBuilder, idempotent: bool) -> Result<Value> {
        let text = self
            .send(req, idempotent)
            .await?
            .text()
            .await
            .unwrap_or_default();
        serde_json::from_str(&text).context("parse clarion response")
    }

    pub async fn request(&self, trace_id: &str) -> Result<Value> {
        if !is_trace_id(trace_id) {
            bail!("invalid trace_id {trace_id:?}: 1 to 64 characters of [A-Za-z0-9_-]");
        }
        let body = json!({ "trace_id": trace_id });
        self.json(self.http.post(self.url("/requests")).json(&body), false)
            .await
    }

    pub async fn requests(&self) -> Result<Value> {
        self.json(self.http.get(self.url("/requests")), true).await
    }

    pub async fn status(&self, request_id: &str) -> Result<Value> {
        let id = checked_uuid("request_id", request_id)?;
        self.json(self.http.get(self.url(&format!("/requests/{id}"))), true)
            .await
    }

    pub async fn record(&self, record_id: &str) -> Result<Value> {
        let id = checked_uuid("record_id", record_id)?;
        self.json(self.http.get(self.url(&format!("/records/{id}"))), true)
            .await
    }

    pub async fn report(&self, record_id: &str) -> Result<Value> {
        let id = checked_uuid("record_id", record_id)?;
        self.json(
            self.http.get(self.url(&format!("/records/{id}/report"))),
            true,
        )
        .await
    }

    pub async fn file(&self, record_id: &str, name: &str) -> Result<Vec<u8>> {
        let id = checked_uuid("record_id", record_id)?;
        if !is_file_name(name) {
            bail!("unsafe file name {name:?}");
        }
        let resp = self
            .send(
                self.http
                    .get(self.url(&format!("/records/{id}/files/{name}"))),
                true,
            )
            .await?;
        let header = resp
            .headers()
            .get(SHA256_HEADER)
            .and_then(|value| value.to_str().ok())
            .map(str::to_owned);
        let bytes = resp.bytes().await.context("read clarion file")?.to_vec();
        if let Some(header) = header {
            let actual = sha256_hex(&bytes);
            if actual != header {
                bail!("{name}: sha256 {actual} differs from the served {header}");
            }
        }
        Ok(bytes)
    }

    pub async fn download(&self, record_id: &str, dir: &Path) -> Result<Download> {
        let id = checked_uuid("record_id", record_id)?;
        let record = self.record(id).await?;
        let planned = plan(&record)?;
        let target = dir.join(id);
        std::fs::create_dir_all(&target).with_context(|| format!("create {}", target.display()))?;
        let target = std::fs::canonicalize(&target).unwrap_or(target);
        let mut files = Vec::with_capacity(planned.release.len());
        for (name, sha256) in &planned.release {
            let bytes = self.file(id, name).await?;
            files.push(write_checked(&target, name, sha256, &bytes)?);
        }
        Ok(Download {
            record_id: id.to_owned(),
            dir: target.display().to_string(),
            verify: verify_commands(&planned, &target)?,
            withheld: planned.withheld,
            files,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn record() -> Value {
        json!({
            "id": "00000000-0000-4000-8000-000000000001",
            "bound_at": "1970-01-01T00:00:00.000Z",
            "cluster": "devnet",
            "program_id": "ClarionProgram11111111111111111111111111111",
            "window_id": 1,
            "files": [
                { "filename": "attestation.json", "sha256": "aa", "withheld": false },
                { "filename": "tracer_params.v1.json", "sha256": "bb", "withheld": true },
                { "filename": "window.json", "sha256": "cc", "withheld": false }
            ]
        })
    }

    #[test]
    fn a_remote_download_lists_urls_and_shell_checks_without_touching_disk() {
        let planned = plan(&record()).unwrap();
        let id = "00000000-0000-4000-8000-000000000001";
        let d = remote_download(id, &planned, "https://aetelier.xyz/").unwrap();
        assert_eq!(d.record_id, id);
        assert_eq!(
            d.files.iter().map(|f| f.url.as_str()).collect::<Vec<_>>(),
            vec![
                format!("https://aetelier.xyz/api/clarion/records/{id}/files/attestation.json"),
                format!("https://aetelier.xyz/api/clarion/records/{id}/files/window.json"),
            ]
        );
        assert_eq!(d.withheld, vec!["tracer_params.v1.json".to_string()]);
        assert_eq!(d.fetch[0], format!("mkdir -p {id}"));
        assert_eq!(
            d.fetch[1],
            format!(
                "curl -fsSL -H \"Authorization: Bearer $AETELIER_API_KEY\" -o {id}/attestation.json https://aetelier.xyz/api/clarion/records/{id}/files/attestation.json"
            )
        );
        assert!(
            d.fetch[2].ends_with("| cut -d' ' -f1)\" = aa"),
            "{}",
            d.fetch[2]
        );
        assert_eq!(d.fetch.len(), 5);
        assert!(d.verify[0].contains("aetelier-clarion-v0.1.0"));
        assert!(d.verify[3].contains(&format!("{id}/attestation.json")));
    }

    #[test]
    fn a_remote_download_refuses_an_id_that_is_not_a_uuid() {
        let planned = plan(&record()).unwrap();
        assert!(remote_download("../etc", &planned, "https://aetelier.xyz").is_err());
    }

    #[test]
    fn ids_and_names_are_checked_before_any_path_is_built() {
        assert!(is_uuid("00000000-0000-4000-8000-000000000001"));
        for id in [
            "",
            "00000000",
            "../00000000-0000-4000-8000-0000000000",
            "00000000x0000-4000-8000-000000000001",
        ] {
            assert!(!is_uuid(id), "{id:?}");
        }
        for name in ["attestation.json", "tracer_params.v1.json", "withheld.json"] {
            assert!(is_file_name(name), "{name}");
        }
        for name in ["", ".env", "..", "a/b", "a\\b", "a b"] {
            assert!(!is_file_name(name), "{name:?}");
        }
        assert!(is_trace_id("tr_0123456789ab"));
        assert!(!is_trace_id("tr 1") && !is_trace_id(""));
    }

    #[test]
    fn the_plan_releases_only_files_that_are_not_withheld() {
        let planned = plan(&record()).unwrap();
        assert_eq!(
            planned.release,
            [
                ("attestation.json".to_owned(), "aa".to_owned()),
                ("window.json".to_owned(), "cc".to_owned())
            ]
        );
        assert_eq!(planned.withheld, ["tracer_params.v1.json"]);
        assert_eq!(planned.window_id, 1);
    }

    #[test]
    fn the_plan_refuses_unbound_records_and_unsafe_names() {
        let mut unbound = record();
        unbound["bound_at"] = Value::Null;
        assert!(plan(&unbound)
            .unwrap_err()
            .to_string()
            .contains("not bound"));
        let mut unsafe_name = record();
        unsafe_name["files"][0]["filename"] = json!("../escape.json");
        assert!(plan(&unsafe_name)
            .unwrap_err()
            .to_string()
            .contains("unsafe"));
    }

    #[test]
    fn verify_commands_build_the_tagged_verifier_and_read_the_window_from_the_cluster_rpc() {
        let planned = plan(&record()).unwrap();
        let commands = verify_commands(&planned, Path::new("/tmp/clarion/record")).unwrap();
        assert_eq!(
            commands,
            [
                "test -d /tmp/clarion/aetelier-clarion-v0.1.0 || git clone --quiet --depth 1 --branch v0.1.0 https://github.com/aetelierxyz/aetelier-clarion /tmp/clarion/aetelier-clarion-v0.1.0",
                "(cd /tmp/clarion/aetelier-clarion-v0.1.0 && cargo build --release --locked --workspace --target-dir target)",
                "/tmp/clarion/aetelier-clarion-v0.1.0/target/release/clarion-admin --rpc-url https://api.devnet.solana.com --program-id ClarionProgram11111111111111111111111111111 show --window-id 1 > /tmp/clarion/record.window.json",
                "/tmp/clarion/aetelier-clarion-v0.1.0/target/release/clarion-formulae verify --attestation /tmp/clarion/record/attestation.json --window /tmp/clarion/record.window.json --artifacts /tmp/clarion/record --formulae-dir /tmp/clarion/aetelier-clarion-v0.1.0/formulae",
            ]
        );
        let mut other = planned.clone();
        other.cluster = "localnet".to_owned();
        assert!(verify_commands(&other, Path::new("/tmp")).is_err());
    }

    #[test]
    fn verify_commands_quote_paths_for_the_shell() {
        let planned = plan(&record()).unwrap();
        let commands = verify_commands(&planned, Path::new("/tmp/my records/record")).unwrap();
        assert!(commands[0].starts_with("test -d '/tmp/my records/aetelier-clarion-v0.1.0' || "));
        assert!(commands[3]
            .ends_with(" --formulae-dir '/tmp/my records/aetelier-clarion-v0.1.0/formulae'"));
    }

    #[test]
    fn shell_words_reach_the_command_unchanged() {
        assert_eq!(
            shell_word("/tmp/clarion/record.window.json"),
            "/tmp/clarion/record.window.json"
        );
        for text in [
            "",
            "my records",
            "it's",
            "~/clarion",
            "$HOME",
            "a;b",
            "a\"b",
            "`id`",
        ] {
            let word = shell_word(text);
            assert!(word.starts_with('\''), "{text:?}");
            let output = std::process::Command::new("sh")
                .arg("-c")
                .arg(format!("printf %s {word}"))
                .output()
                .unwrap();
            assert_eq!(String::from_utf8(output.stdout).unwrap(), text, "{text:?}");
        }
    }

    #[test]
    fn a_file_is_written_only_when_its_hash_matches() {
        let dir = std::env::temp_dir().join(format!("clarion-mcp-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let bytes = b"{\"ok\":true}\n";
        let written = write_checked(&dir, "fillrates.json", &sha256_hex(bytes), bytes).unwrap();
        assert_eq!(std::fs::read(&written.path).unwrap(), bytes);
        assert_eq!(written.bytes, bytes.len());
        let refused = write_checked(&dir, "other.json", "00", bytes).unwrap_err();
        assert!(refused.to_string().contains("differs"));
        assert!(!dir.join("other.json").exists());
        assert!(write_checked(&dir, "../escape.json", &sha256_hex(bytes), bytes).is_err());
        std::fs::remove_dir_all(&dir).unwrap();
    }
}

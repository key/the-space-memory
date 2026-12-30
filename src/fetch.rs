//! Network fetches for `tsm setup`: the ruri model snapshot (HuggingFace Hub)
//! and the Japanese WordNet DB.
//!
//! Both go through reqwest built with native roots, so CA certificates from
//! `SSL_CERT_FILE` / `SSL_CERT_DIR` or the system store are trusted in addition
//! to the bundled Mozilla roots. That is what makes `tsm setup` work behind a
//! TLS-inspecting proxy.

use std::future::Future;
use std::path::{Path, PathBuf};

use anyhow::Context;

use crate::config;

/// HuggingFace model id for the embedding model.
pub const RURI_MODEL_ID: &str = "cl-nagoya/ruri-v3-30m";
/// WordNet release version mirrored into the cache as `sources/wnjpn-<ver>.db`.
pub const WORDNET_VERSION: &str = "v1.1";
/// Upstream WordNet archive URL.
pub const WORDNET_URL: &str = "https://github.com/bond-lab/wnja/releases/download/v1.1/wnjpn.db.gz";
/// HuggingFace Hub base URL.
const HF_ENDPOINT: &str = "https://huggingface.co";

/// Ensure the ruri model snapshot is present in the HuggingFace cache and return
/// its snapshot directory.
pub fn fetch_ruri_snapshot() -> anyhow::Result<PathBuf> {
    fetch_ruri_snapshot_from(HF_ENDPOINT, hf_hub::Cache::default())
        .map_err(|e| e.context("cannot fetch the embedding model"))
        .map_err(with_recovery_hint)
}

fn fetch_ruri_snapshot_from(endpoint: &str, cache: hf_hub::Cache) -> anyhow::Result<PathBuf> {
    let api = hf_hub::api::tokio::ApiBuilder::from_cache(cache)
        .with_endpoint(endpoint.to_string())
        .build()?;
    let repo = api.model(RURI_MODEL_ID.to_string());
    // Pull every required file so the snapshot dir is complete, then derive the
    // snapshot directory from one of them.
    let last = block_on(async {
        let mut last: Option<PathBuf> = None;
        for file in config::MODEL_FILES {
            last = Some(repo.get(file).await?);
        }
        anyhow::Ok(last)
    })?;
    let any_path = last.context("MODEL_FILES is empty")?;
    let snapshot_dir = any_path
        .parent()
        .context("model file has no parent snapshot dir")?
        .to_path_buf();
    Ok(snapshot_dir)
}

/// Download + decompress the WordNet DB into `sources_path` if it is missing.
pub fn ensure_wordnet_source(sources_path: &Path) -> anyhow::Result<()> {
    if sources_path.is_file() {
        return Ok(());
    }
    println!("Downloading WordNet DB from {WORDNET_URL}...");
    download_wordnet(WORDNET_URL, sources_path)
        .map_err(|e| e.context("cannot fetch the WordNet DB"))
        .map_err(with_recovery_hint)
}

/// Uses tmp + rename for atomicity.
fn download_wordnet(url: &str, sources_path: &Path) -> anyhow::Result<()> {
    let client = reqwest::Client::builder()
        .user_agent(concat!("tsm/", env!("CARGO_PKG_VERSION")))
        .build()?;
    let gz_data = block_on(async {
        let resp = client.get(url).send().await?.error_for_status()?;
        anyhow::Ok(resp.bytes().await?)
    })?;
    let mut decoder = flate2::read::GzDecoder::new(&gz_data[..]);
    let parent = sources_path
        .parent()
        .context("sources_path has no parent")?;
    std::fs::create_dir_all(parent)?;
    let tmp_path = sources_path.with_extension("db.tmp");
    let mut out = std::fs::File::create(&tmp_path)?;
    std::io::copy(&mut decoder, &mut out)?;
    std::fs::rename(&tmp_path, sources_path)?;
    Ok(())
}

/// Drive one download to completion on a throwaway single-threaded runtime.
fn block_on<T>(fut: impl Future<Output = anyhow::Result<T>>) -> anyhow::Result<T> {
    tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()?
        .block_on(fut)
}

/// Append what to check and how to install the files by hand to a fetch error.
fn with_recovery_hint(err: anyhow::Error) -> anyhow::Error {
    let hint = recovery_hint(
        &format!("{err:#}"),
        std::env::var_os("SSL_CERT_FILE").as_deref().map(Path::new),
        &config::cache_models_dir(),
        &config::cache_wordnet_db_path(),
    );
    anyhow::anyhow!("{err:#}\n\n{hint}")
}

fn recovery_hint(
    cause: &str,
    ssl_cert_file: Option<&Path>,
    model_dir: &Path,
    wordnet_db: &Path,
) -> String {
    let check = if cause.contains("certificate") {
        let current = match ssl_cert_file {
            None => "not set".to_string(),
            Some(p) if p.is_file() => p.display().to_string(),
            Some(p) => format!("{} (file not found)", p.display()),
        };
        format!(
            "The server's TLS certificate is not trusted. If you are behind a proxy that \
             inspects HTTPS,\npoint SSL_CERT_FILE (or SSL_CERT_DIR) at its CA certificate in PEM \
             format, or add that\ncertificate to the system store. SSL_CERT_FILE is currently: \
             {current}"
        )
    } else {
        "Check the network connection. If you are behind a proxy, check its settings \
         (HTTPS_PROXY / NO_PROXY)\nand its CA certificate (SSL_CERT_FILE / SSL_CERT_DIR)."
            .to_string()
    };
    format!(
        "{check}\n\n\
         To install the files by hand instead:\n  \
         1. Put {files} from {HF_ENDPOINT}/{RURI_MODEL_ID} into\n     {model}\n  \
         2. Decompress {WORDNET_URL} to\n     {wordnet}\n  \
         3. Run `tsm init` in your workspace.",
        files = config::MODEL_FILES.join(", "),
        model = model_dir.display(),
        wordnet = wordnet_db.display(),
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::{BufRead, BufReader, Read, Write};
    use std::net::TcpListener;
    use std::sync::Arc;

    const COMMIT: &str = "0123456789abcdef0123456789abcdef01234567";

    /// HTTPS server on localhost whose certificate chains to a private CA, like
    /// the ones a TLS-inspecting proxy presents.
    struct PrivateCaServer {
        base_url: String,
        ca_pem: String,
    }

    impl PrivateCaServer {
        fn start() -> Self {
            let ca_key = rcgen::KeyPair::generate().unwrap();
            let mut ca_params = rcgen::CertificateParams::new(Vec::<String>::new()).unwrap();
            ca_params.is_ca = rcgen::IsCa::Ca(rcgen::BasicConstraints::Unconstrained);
            let ca_cert = ca_params.self_signed(&ca_key).unwrap();
            let issuer = rcgen::Issuer::new(ca_params, ca_key);

            let key = rcgen::KeyPair::generate().unwrap();
            let cert = rcgen::CertificateParams::new(vec!["localhost".to_string()])
                .unwrap()
                .signed_by(&key, &issuer)
                .unwrap();
            let tls = rustls::ServerConfig::builder_with_provider(Arc::new(
                rustls::crypto::aws_lc_rs::default_provider(),
            ))
            .with_safe_default_protocol_versions()
            .unwrap()
            .with_no_client_auth()
            .with_single_cert(
                vec![cert.der().clone()],
                rustls::pki_types::PrivatePkcs8KeyDer::from(key.serialize_der()).into(),
            )
            .unwrap();
            let tls = Arc::new(tls);

            let listener = TcpListener::bind("127.0.0.1:0").unwrap();
            let port = listener.local_addr().unwrap().port();
            std::thread::spawn(move || {
                for tcp in listener.incoming().flatten() {
                    let tls = tls.clone();
                    std::thread::spawn(move || {
                        let conn = rustls::ServerConnection::new(tls).unwrap();
                        // A client that rejects the certificate ends in an I/O error.
                        let _ = serve_one(rustls::StreamOwned::new(conn, tcp));
                    });
                }
            });
            Self {
                base_url: format!("https://localhost:{port}"),
                ca_pem: ca_cert.pem(),
            }
        }
    }

    /// Answer one request: model files the way HuggingFace Hub does (ranged,
    /// with commit/etag headers), `/wnjpn.db.gz`, and 404 for the rest.
    fn serve_one(stream: impl Read + Write) -> std::io::Result<()> {
        let mut reader = BufReader::new(stream);
        let mut request_line = String::new();
        reader.read_line(&mut request_line)?;
        let mut range = None;
        loop {
            let mut line = String::new();
            if reader.read_line(&mut line)? == 0 || line == "\r\n" {
                break;
            }
            let line = line.to_ascii_lowercase();
            if let Some(v) = line.trim_end().strip_prefix("range: bytes=") {
                let (start, end) = v.split_once('-').unwrap();
                range = Some((
                    start.parse::<usize>().unwrap(),
                    end.parse::<usize>().unwrap_or(usize::MAX),
                ));
            }
        }
        let path = request_line.split(' ').nth(1).unwrap_or_default();
        let hub_prefix = format!("/{RURI_MODEL_ID}/resolve/main/");
        let (status, body) = if let Some(file) = path.strip_prefix(&hub_prefix) {
            ("206 Partial Content", model_file_body(file).into_bytes())
        } else if path == "/wnjpn.db.gz" {
            ("200 OK", gzip(b"wordnet-db"))
        } else {
            ("404 Not Found", Vec::new())
        };
        let total = body.len();
        let (start, end) = match range {
            Some((s, e)) => (s, e.min(total - 1)),
            None => (0, total.saturating_sub(1)),
        };
        let part = if total == 0 {
            &[][..]
        } else {
            &body[start..=end]
        };
        let mut stream = reader.into_inner();
        write!(
            stream,
            "HTTP/1.1 {status}\r\nContent-Length: {}\r\nContent-Range: bytes {start}-{end}/{total}\r\n\
             ETag: \"{}\"\r\nX-Repo-Commit: {COMMIT}\r\nConnection: close\r\n\r\n",
            part.len(),
            path.replace('/', "-"),
        )?;
        stream.write_all(part)?;
        stream.flush()
    }

    fn model_file_body(file: &str) -> String {
        format!("content of {file}")
    }

    fn gzip(data: &[u8]) -> Vec<u8> {
        let mut enc = flate2::write::GzEncoder::new(Vec::new(), flate2::Compression::fast());
        enc.write_all(data).unwrap();
        enc.finish().unwrap()
    }

    /// Sets environment variables for one test and restores them on drop.
    struct EnvGuard(Vec<(&'static str, Option<std::ffi::OsString>)>);

    impl EnvGuard {
        fn set(vars: &[(&'static str, Option<&Path>)]) -> Self {
            let mut saved = Vec::new();
            // The test server is local; a developer's proxy must not see it.
            let no_proxy = [
                ("NO_PROXY", Some(Path::new("localhost"))),
                ("no_proxy", Some(Path::new("localhost"))),
            ];
            for (key, value) in no_proxy.iter().chain(vars) {
                saved.push((*key, std::env::var_os(key)));
                match value {
                    Some(v) => std::env::set_var(key, v),
                    None => std::env::remove_var(key),
                }
            }
            Self(saved)
        }
    }

    impl Drop for EnvGuard {
        fn drop(&mut self) {
            for (key, value) in self.0.drain(..) {
                match value {
                    Some(v) => std::env::set_var(key, v),
                    None => std::env::remove_var(key),
                }
            }
        }
    }

    #[test]
    #[serial_test::serial]
    fn model_fetch_trusts_ca_from_ssl_cert_file() {
        let tmp = tempfile::TempDir::new().unwrap();
        let server = PrivateCaServer::start();
        let ca = tmp.path().join("ca.pem");
        std::fs::write(&ca, &server.ca_pem).unwrap();
        let _env = EnvGuard::set(&[("SSL_CERT_FILE", Some(&ca)), ("SSL_CERT_DIR", None)]);

        let cache = hf_hub::Cache::new(tmp.path().join("hub"));
        let dir = fetch_ruri_snapshot_from(&server.base_url, cache).unwrap();

        for f in config::MODEL_FILES {
            assert_eq!(
                std::fs::read_to_string(dir.join(f)).unwrap(),
                model_file_body(f)
            );
        }
    }

    #[test]
    #[serial_test::serial]
    fn wordnet_fetch_trusts_ca_from_ssl_cert_file() {
        let tmp = tempfile::TempDir::new().unwrap();
        let server = PrivateCaServer::start();
        let ca = tmp.path().join("ca.pem");
        std::fs::write(&ca, &server.ca_pem).unwrap();
        let _env = EnvGuard::set(&[("SSL_CERT_FILE", Some(&ca)), ("SSL_CERT_DIR", None)]);

        let dst = tmp.path().join("sources/wnjpn.db");
        download_wordnet(&format!("{}/wnjpn.db.gz", server.base_url), &dst).unwrap();

        assert_eq!(std::fs::read(&dst).unwrap(), b"wordnet-db");
    }

    #[test]
    #[serial_test::serial]
    fn untrusted_ca_error_names_the_cause_and_the_way_out() {
        let tmp = tempfile::TempDir::new().unwrap();
        let server = PrivateCaServer::start();
        let missing = tmp.path().join("missing.pem");
        let _env = EnvGuard::set(&[("SSL_CERT_FILE", Some(&missing)), ("SSL_CERT_DIR", None)]);

        let cache = hf_hub::Cache::new(tmp.path().join("hub"));
        let model_err = fetch_ruri_snapshot_from(&server.base_url, cache).unwrap_err();
        let wordnet_err = download_wordnet(
            &format!("{}/wnjpn.db.gz", server.base_url),
            &tmp.path().join("wnjpn.db"),
        )
        .unwrap_err();

        for err in [model_err, wordnet_err] {
            let msg = with_recovery_hint(err).to_string();
            assert!(msg.contains("UnknownIssuer"), "{msg}");
            assert!(msg.contains("certificate is not trusted"), "{msg}");
            assert!(msg.contains("missing.pem (file not found)"), "{msg}");
        }
    }

    #[test]
    #[serial_test::serial]
    fn wordnet_http_error_leaves_no_file() {
        let tmp = tempfile::TempDir::new().unwrap();
        let server = PrivateCaServer::start();
        let ca = tmp.path().join("ca.pem");
        std::fs::write(&ca, &server.ca_pem).unwrap();
        let _env = EnvGuard::set(&[("SSL_CERT_FILE", Some(&ca)), ("SSL_CERT_DIR", None)]);

        let dst = tmp.path().join("wnjpn.db");
        let err = download_wordnet(&format!("{}/nope", server.base_url), &dst).unwrap_err();

        assert!(format!("{err:#}").contains("404"));
        assert!(!dst.exists());
    }

    #[test]
    fn existing_wordnet_source_is_not_downloaded_again() {
        let tmp = tempfile::TempDir::new().unwrap();
        let dst = tmp.path().join("wnjpn.db");
        std::fs::write(&dst, "placed by hand").unwrap();

        ensure_wordnet_source(&dst).unwrap();

        assert_eq!(std::fs::read_to_string(&dst).unwrap(), "placed by hand");
    }

    #[test]
    fn recovery_hint_lists_manual_placement_paths() {
        let model = Path::new("/c/models/ruri-v3-30m");
        let wordnet = Path::new("/c/wnjpn.db");

        let network = recovery_hint("connection refused", None, model, wordnet);
        let tls = recovery_hint("invalid peer certificate", None, model, wordnet);

        for hint in [&network, &tls] {
            assert!(hint.contains("/c/models/ruri-v3-30m"), "{hint}");
            assert!(hint.contains("/c/wnjpn.db"), "{hint}");
            assert!(hint.contains("model.safetensors"), "{hint}");
            assert!(hint.contains("SSL_CERT_FILE"), "{hint}");
        }
        assert!(network.contains("HTTPS_PROXY"));
        assert!(tls.contains("currently: not set"));
    }
}

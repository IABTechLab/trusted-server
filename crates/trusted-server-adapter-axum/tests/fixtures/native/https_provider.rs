//! Task-owned HTTPS provider with a private CA and independent request receipts.

use std::fs::{self, File};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::thread;
use std::time::{Duration, Instant};

use serde_json::Value;
use tempfile::TempDir;

pub(super) struct HttpsProvider {
    root: TempDir,
    child: Child,
    pub(super) endpoint: String,
}

fn finish(mut child: Child, log: &Path) {
    let deadline = Instant::now() + Duration::from_secs(15);
    loop {
        if let Some(status) = child
            .try_wait()
            .expect("should inspect certificate generator")
        {
            assert!(
                status.success(),
                "should generate fixture certificates: {}",
                fs::read_to_string(log).unwrap_or_default()
            );
            return;
        }
        if Instant::now() >= deadline {
            child.kill().expect("should bound certificate generation");
            child.wait().expect("should reap certificate generator");
            assert!(
                Instant::now() < deadline,
                "should finish fixture certificate generation within deadline"
            );
        }
        thread::sleep(Duration::from_millis(20));
    }
}

impl HttpsProvider {
    pub(super) fn start() -> Self {
        let root = tempfile::tempdir().expect("should isolate HTTPS fixture keys");
        fs::write(
            root.path().join("leaf.ext"),
            "subjectAltName=IP:127.0.0.1\nbasicConstraints=CA:FALSE\nkeyUsage=digitalSignature,keyEncipherment\nextendedKeyUsage=serverAuth\n",
        )
        .expect("should describe only the loopback server certificate");
        let commands: &[&[&str]] = &[
            &[
                "req",
                "-x509",
                "-newkey",
                "rsa:2048",
                "-nodes",
                "-keyout",
                "ca.key",
                "-out",
                "ca.pem",
                "-days",
                "1",
                "-subj",
                "/CN=Example fixture CA",
                "-addext",
                "basicConstraints=critical,CA:TRUE",
                "-addext",
                "keyUsage=critical,keyCertSign,cRLSign",
            ],
            &[
                "req",
                "-newkey",
                "rsa:2048",
                "-nodes",
                "-keyout",
                "leaf.key",
                "-out",
                "leaf.csr",
                "-subj",
                "/CN=Example loopback fixture",
            ],
            &[
                "x509",
                "-req",
                "-in",
                "leaf.csr",
                "-CA",
                "ca.pem",
                "-CAkey",
                "ca.key",
                "-CAcreateserial",
                "-out",
                "leaf.pem",
                "-days",
                "1",
                "-extfile",
                "leaf.ext",
            ],
        ];
        for (index, arguments) in commands.iter().enumerate() {
            let log_path = root.path().join(format!("openssl-{index}.log"));
            let log =
                File::create(&log_path).expect("should retain bounded certificate diagnostics");
            let child = Command::new("openssl")
                .args(*arguments)
                .current_dir(root.path())
                .stdin(Stdio::null())
                .stdout(Stdio::from(
                    log.try_clone().expect("should clone fixture log"),
                ))
                .stderr(Stdio::from(log))
                .spawn()
                .expect("should launch installed OpenSSL for ephemeral fixture certificates");
            finish(child, &log_path);
        }
        let log =
            File::create(root.path().join("server.log")).expect("should create TLS fixture log");
        let child = Command::new("python3")
            .arg(
                Path::new(env!("CARGO_MANIFEST_DIR"))
                    .join("tests/fixtures/native/https_provider.py"),
            )
            .arg(root.path())
            .env_clear()
            .env(
                "PATH",
                std::env::var_os("PATH").expect("should retain installed fixture tools"),
            )
            .stdin(Stdio::null())
            .stdout(Stdio::from(log.try_clone().expect("should clone TLS log")))
            .stderr(Stdio::from(log))
            .spawn()
            .expect("should launch Python standard-library TLS fixture");
        let mut provider = Self {
            root,
            child,
            endpoint: String::new(),
        };
        let deadline = Instant::now() + Duration::from_secs(5);
        loop {
            if let Ok(bytes) = fs::read(provider.root.path().join("ready.json")) {
                let ready: Value =
                    serde_json::from_slice(&bytes).expect("should parse TLS ready receipt");
                let port = ready["port"]
                    .as_u64()
                    .expect("should report bound TLS port");
                provider.endpoint = format!("https://127.0.0.1:{port}/gs/v2");
                return provider;
            }
            assert!(
                provider
                    .child
                    .try_wait()
                    .expect("should inspect TLS fixture")
                    .is_none(),
                "should keep TLS fixture alive: {}",
                fs::read_to_string(provider.root.path().join("server.log")).unwrap_or_default()
            );
            assert!(
                Instant::now() < deadline,
                "should bind TLS fixture within deadline"
            );
            thread::sleep(Duration::from_millis(20));
        }
    }

    pub(super) fn ca_file(&self) -> PathBuf {
        self.root.path().join("ca.pem")
    }

    pub(super) fn receipts(&self, name: &str) -> Vec<Value> {
        fs::read_to_string(self.root.path().join(name))
            .unwrap_or_default()
            .lines()
            .map(|line| serde_json::from_str(line).expect("should decode independent TLS receipt"))
            .collect()
    }
}

impl Drop for HttpsProvider {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

//! `kruxiaflow api-key` against a real server: a key the CLI creates is
//! accepted by a server that requires authentication, until the CLI revokes it.
//!
//! Requires DATABASE_URL, migrated (provided by scripts/test.sh and CI);
//! the test skips with a notice when it is absent. Unix-only, like the other
//! tests that boot a server.

#![cfg(unix)]

use std::io::{Read, Write};
use std::net::{TcpListener, TcpStream};
use std::process::{Child, Command, Output, Stdio};
use std::time::{Duration, Instant};

// Committed test-only RSA keypair, shared with the api crate's auth tests
const PRIVATE_KEY: &str = include_str!("../../oauth/tests/private.pem");
const PUBLIC_KEY: &str = include_str!("../../oauth/tests/public.pem");

/// A route that requires authentication and needs nothing else
const PROTECTED: &str = "/api/v1/llm/providers";

fn free_port() -> u16 {
    TcpListener::bind("127.0.0.1:0")
        .expect("bind ephemeral port")
        .local_addr()
        .expect("local addr")
        .port()
}

/// Minimal HTTP/1.0 GET with an optional Bearer value; returns the status
fn http_status(port: u16, path: &str, bearer: Option<&str>) -> Option<u16> {
    let mut stream = TcpStream::connect(("127.0.0.1", port)).ok()?;
    stream.set_read_timeout(Some(Duration::from_secs(5))).ok()?;
    let authorization = bearer
        .map(|value| format!("Authorization: Bearer {value}\r\n"))
        .unwrap_or_default();
    write!(
        stream,
        "GET {path} HTTP/1.0\r\nHost: 127.0.0.1\r\n{authorization}Connection: close\r\n\r\n"
    )
    .ok()?;
    let mut response = String::new();
    stream.read_to_string(&mut response).ok()?;
    response.split_whitespace().nth(1)?.parse().ok()
}

fn api_key(db_url: &str, args: &[&str]) -> Output {
    Command::new(env!("CARGO_BIN_EXE_kruxiaflow"))
        .arg("api-key")
        .args(args)
        .env("DATABASE_URL", db_url)
        .output()
        .expect("run kruxiaflow api-key")
}

fn stdout(output: &Output) -> String {
    String::from_utf8_lossy(&output.stdout).to_string()
}

fn stderr(output: &Output) -> String {
    String::from_utf8_lossy(&output.stderr).to_string()
}

/// A server that requires authentication; killed when dropped
struct Server {
    child: Child,
    port: u16,
}

impl Server {
    fn start(db_url: &str) -> Self {
        let port = free_port();
        let child = Command::new(env!("CARGO_BIN_EXE_kruxiaflow"))
            .args([
                "serve",
                "--no-worker",
                "--bind",
                "127.0.0.1",
                "--port",
                &port.to_string(),
            ])
            .env("DATABASE_URL", db_url)
            .env("KRUXIAFLOW_OAUTH_RSA_PRIVATE_KEY_PEM", PRIVATE_KEY)
            .env("KRUXIAFLOW_OAUTH_RSA_PUBLIC_KEY_PEM", PUBLIC_KEY)
            .env("KRUXIAFLOW_CLIENT_SECRET", "api-key-cli-test")
            .env("KRUXIAFLOW_MCP_ENABLED", "false")
            .env_remove("KRUXIAFLOW_INSECURE_DEV")
            .env_remove("KRUXIAFLOW_CACHE_PROVIDER") // default: noop
            .stdout(Stdio::null())
            .stderr(Stdio::piped())
            .spawn()
            .expect("spawn serve");
        let mut server = Server { child, port };

        // Wait for liveness (debug binaries under coverage start slowly)
        let deadline = Instant::now() + Duration::from_secs(60);
        while Instant::now() < deadline {
            if http_status(port, "/health", None) == Some(200) {
                return server;
            }
            if server.child.try_wait().expect("try_wait").is_some() {
                panic!(
                    "serve exited before becoming live\nstderr:\n{}",
                    server.stderr()
                );
            }
            std::thread::sleep(Duration::from_millis(250));
        }
        panic!(
            "serve did not become live within 60s\nstderr:\n{}",
            server.stderr()
        );
    }

    fn stderr(&mut self) -> String {
        let _ = self.child.kill();
        let _ = self.child.wait();
        let mut out = String::new();
        if let Some(stderr) = self.child.stderr.as_mut() {
            let _ = stderr.read_to_string(&mut out);
        }
        out
    }

    fn status(&self, bearer: Option<&str>) -> Option<u16> {
        http_status(self.port, PROTECTED, bearer)
    }
}

impl Drop for Server {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

#[test]
fn a_key_the_cli_creates_is_accepted_until_the_cli_revokes_it() {
    let Ok(db_url) = std::env::var("DATABASE_URL") else {
        eprintln!("skipping api-key CLI test: DATABASE_URL not set");
        return;
    };
    // The database is shared with other tests and other runs
    let name = format!("cli-test-{}", std::process::id());
    let server = Server::start(&db_url);

    // The server requires a credential
    assert_eq!(server.status(None), Some(401));

    // create: the key, alone, on stdout
    let created = api_key(&db_url, &["create", "--name", &name]);
    assert!(created.status.success(), "create: {}", stderr(&created));
    let key = stdout(&created).trim().to_string();
    assert!(key.starts_with("kfk_"), "stdout: {:?}", stdout(&created));
    assert_eq!(stdout(&created), format!("{key}\n"));
    assert!(stderr(&created).contains("shown this once"));
    assert!(!stderr(&created).contains(&key));

    // The server accepts it
    assert_eq!(server.status(Some(&key)), Some(200));

    // A second key of that name is refused while the first is in use
    let again = api_key(&db_url, &["create", "--name", &name]);
    assert!(!again.status.success());
    assert!(stdout(&again).is_empty());
    assert!(stderr(&again).contains("is in use"), "{}", stderr(&again));

    // list: the name and its status, never the key
    let listed = api_key(&db_url, &["list"]);
    assert!(listed.status.success(), "list: {}", stderr(&listed));
    let row = stdout(&listed)
        .lines()
        .find(|line| line.starts_with(&name))
        .map(str::to_string)
        .unwrap_or_else(|| panic!("no row for {name} in:\n{}", stdout(&listed)));
    assert!(row.contains("active") && row.contains("never"), "{row}");
    assert!(!stdout(&listed).contains(&key));

    // revoke: the running server refuses the key at the next request
    let revoked = api_key(&db_url, &["revoke", "--name", &name]);
    assert!(revoked.status.success(), "revoke: {}", stderr(&revoked));
    assert_eq!(server.status(Some(&key)), Some(401));

    // Nothing left to revoke under that name
    let twice = api_key(&db_url, &["revoke", "--name", &name]);
    assert!(!twice.status.success());
    assert!(
        stderr(&twice).contains("No API key named"),
        "{}",
        stderr(&twice)
    );

    // The name is free again, and the new key is another key
    let recreated = api_key(
        &db_url,
        &["create", "--name", &name, "--expires-in-days", "1"],
    );
    assert!(
        recreated.status.success(),
        "recreate: {}",
        stderr(&recreated)
    );
    let new_key = stdout(&recreated).trim().to_string();
    assert_ne!(new_key, key);
    assert!(
        stderr(&recreated).contains("expires 20"),
        "{}",
        stderr(&recreated)
    );
    assert_eq!(server.status(Some(&new_key)), Some(200));
    assert_eq!(server.status(Some(&key)), Some(401));

    // Leave no key in use behind
    assert!(
        api_key(&db_url, &["revoke", "--name", &name])
            .status
            .success()
    );
}

#[test]
fn a_name_that_is_not_allowed_is_refused_with_the_reason() {
    let Ok(db_url) = std::env::var("DATABASE_URL") else {
        eprintln!("skipping api-key CLI test: DATABASE_URL not set");
        return;
    };

    let output = api_key(&db_url, &["create", "--name", "has space"]);

    assert!(!output.status.success());
    assert!(stdout(&output).is_empty());
    assert!(
        stderr(&output).contains("' ' is not allowed"),
        "{}",
        stderr(&output)
    );
}

#[test]
fn expiry_must_be_at_least_a_day() {
    let output = Command::new(env!("CARGO_BIN_EXE_kruxiaflow"))
        .args(["api-key", "create", "--name", "x", "--expires-in-days", "0"])
        .env("DATABASE_URL", "postgres://unused")
        .output()
        .expect("run kruxiaflow api-key");

    assert!(!output.status.success());
    assert!(
        stderr(&output).contains("--expires-in-days"),
        "{}",
        stderr(&output)
    );
}

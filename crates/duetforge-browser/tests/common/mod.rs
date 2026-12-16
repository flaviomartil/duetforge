#![allow(dead_code)]

use std::path::{Path, PathBuf};
use std::time::Duration;

pub struct Scratch(PathBuf);

impl Scratch {
    pub fn new(tag: &str) -> Self {
        let dir = std::env::temp_dir().join(format!(
            "duetforge-{tag}-{}-{}",
            std::process::id(),
            uuid::Uuid::new_v4().simple()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(0o700)).unwrap();
        }
        Scratch(std::fs::canonicalize(&dir).unwrap())
    }

    pub fn path(&self) -> &Path {
        &self.0
    }
}

impl Drop for Scratch {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

#[derive(Clone, Copy, PartialEq)]
pub enum List {
    Normal,
    Hangs,
    NotFound,
    Chunked,
    Oversize,
}

pub fn ok(body: &str) -> String {
    format!(
        "HTTP/1.1 200 OK\r\nContent-Type:application/json; charset=UTF-8\r\nContent-Length:{}\r\nConnection: close\r\n\r\n{body}",
        body.len()
    )
}

pub fn devtools_reply(path: &str, mode: List, version: &str, list: &str) -> Option<String> {
    Some(match (path, mode) {
        ("/json/version", _) => ok(version),
        ("/json/list", List::Normal) => ok(list),
        ("/json/list", List::Hangs) => {
            std::thread::sleep(Duration::from_secs(10));
            return None;
        }
        ("/json/list", List::Chunked) => format!(
            "HTTP/1.1 200 OK\r\nTransfer-Encoding: chunked\r\nConnection: close\r\n\r\n{:x}\r\n{list}\r\n0\r\n\r\n",
            list.len()
        ),
        ("/json/list", List::Oversize) => format!(
            "HTTP/1.1 200 OK\r\nContent-Length:{}\r\nConnection: close\r\n\r\n{list}",
            2 << 20
        ),
        _ => "HTTP/1.1 404 Not Found\r\nContent-Length:2\r\nConnection: close\r\n\r\n{}".to_string(),
    })
}

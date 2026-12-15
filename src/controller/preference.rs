//! Device-specific policy only. Never persist ICE credentials, endpoints or account data.
use super::Mode;
use anyhow::{Context, Result, ensure};
use serde::{Deserialize, Serialize};
use std::path::{Path, PathBuf};

#[derive(Serialize, Deserialize)]
struct Preference {
    mode: Mode,
}

fn path(device: &str) -> Result<PathBuf> {
    ensure!(
        !device.is_empty()
            && device
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'-')),
        "设备号无效"
    );
    let home = std::env::var_os("HOME").context("缺少 HOME")?;
    Ok(PathBuf::from(home)
        .join(".config/uunet/routes")
        .join(format!("{device}.json")))
}

fn read(file: &Path) -> Result<Mode> {
    match std::fs::read(file) {
        Ok(data) => Ok(serde_json::from_slice::<Preference>(&data)?.mode),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(Mode::Auto),
        Err(e) => Err(e.into()),
    }
}

pub(crate) fn load(device: &str) -> Mode {
    path(device).and_then(|p| read(&p)).unwrap_or_else(|error| {
        tracing::warn!(%error,"线路偏好不可读，使用智能选路");
        Mode::Auto
    })
}

fn write(file: &Path, mode: Mode) -> Result<()> {
    std::fs::create_dir_all(file.parent().context("线路偏好目录无效")?)?;
    let tmp = file.with_extension(format!("{}.tmp", uuid::Uuid::new_v4()));
    let data = serde_json::to_vec(&Preference { mode })?;
    if let Err(e) = std::fs::write(&tmp, data).and_then(|_| std::fs::rename(&tmp, file)) {
        let _ = std::fs::remove_file(tmp);
        return Err(e.into());
    }
    Ok(())
}

/// The saved preference survives temporary fallback. The next retry can skip
/// TLS once if the connection failed while negotiating a new generation.
pub(super) struct Plan {
    pub mode: Mode,
    pub fallback: bool,
    stored: Mode,
}
impl Plan {
    pub fn new(device: &str, mode: Mode) -> Self {
        Self {
            mode,
            stored: load(device),
            fallback: false,
        }
    }
    pub fn remember(&mut self, device: &str, mode: Mode) {
        self.mode = mode;
        self.fallback = false;
        if self.stored == mode {
            return;
        }
        match path(device).and_then(|p| write(&p, mode)) {
            Ok(()) => self.stored = mode,
            Err(error) => tracing::warn!(%error,"线路偏好仅在当前进程生效"),
        }
    }
}

#[test]
fn preferences_are_isolated_and_replaceable() {
    let dir = std::env::temp_dir().join(uuid::Uuid::new_v4().to_string());
    let a = dir.join("a.json");
    let b = dir.join("b.json");
    assert_eq!(read(&a).unwrap(), Mode::Auto);
    write(&a, Mode::Tls).unwrap();
    write(&b, Mode::Relay).unwrap();
    assert_eq!(read(&a).unwrap(), Mode::Tls);
    write(&a, Mode::Auto).unwrap();
    assert_eq!(read(&a).unwrap(), Mode::Auto);
    assert_eq!(read(&b).unwrap(), Mode::Relay);
    assert!(path("../bad").is_err());
    std::fs::remove_dir_all(dir).unwrap();
}

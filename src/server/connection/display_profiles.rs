//! Host-side logical display preferences for an unmodified iOS controller.
use super::{display_service, AuthConnType, BoolOption, Connection, AUTHED_CONNS};
use crate::platform;
use core_graphics::display::CGDisplay;
use hbb_common::{
    config::Config,
    log,
    sha2::{Digest, Sha256},
    tokio, ResultType,
};
use serde_derive::{Deserialize, Serialize};
use std::{
    collections::BTreeMap,
    fs,
    io::ErrorKind,
    os::unix::fs::OpenOptionsExt,
    path::{Path, PathBuf},
    sync::{mpsc, Mutex},
    time::Duration,
};

type Size = (i32, i32);

#[derive(Serialize, Deserialize)]
struct Settings {
    default_size: Size,
    restore_seconds: u64,
    #[serde(default)]
    peer_ids: Vec<String>,
}

impl Settings {
    fn accepts(&self, id: &str) -> bool {
        !id.is_empty() && (self.peer_ids.is_empty() || self.peer_ids.iter().any(|v| v == id))
    }
}

#[derive(Default, Serialize, Deserialize)]
#[serde(transparent)]
struct Modes(BTreeMap<String, Size>);

impl Modes {
    fn read(path: &Path) -> ResultType<Self> {
        match fs::read(path) {
            Ok(data) => Ok(serde_json::from_slice(&data)?),
            Err(e) if e.kind() == ErrorKind::NotFound => Ok(Self::default()),
            Err(e) => Err(e.into()),
        }
    }

    fn remember(&mut self, path: &Path, key: String, size: Size) -> ResultType<()> {
        use std::io::Write;
        if self.0.get(&key) == Some(&size) {
            return Ok(());
        }
        let tmp = path.with_extension(format!("{}.tmp", uuid::Uuid::new_v4()));
        let mut out = fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(0o600)
            .open(&tmp)?;
        let mut updated = self.0.clone();
        updated.insert(key, size);
        let result = out
            .write_all(&serde_json::to_vec_pretty(&updated)?)
            .and_then(|_| fs::rename(&tmp, path));
        if let Err(e) = result {
            if let Err(cleanup) = fs::remove_file(&tmp) {
                log::warn!("Display profile cleanup failed: {cleanup}");
            }
            return Err(e.into());
        }
        self.0 = updated;
        Ok(())
    }
}

struct Profile {
    path: PathBuf,
    settings: Settings,
    modes: Modes,
}

fn peer_file(id: &str) -> String {
    format!("ios-{:x}.json", Sha256::digest(id.as_bytes()))
}

fn load(dir: &Path, id: &str) -> ResultType<Option<Profile>> {
    let settings: Settings = match fs::read(dir.join("ios.json")) {
        Ok(data) => serde_json::from_slice(&data)?,
        Err(e) if e.kind() == ErrorKind::NotFound => return Ok(None),
        Err(e) => return Err(e.into()),
    };
    if !settings.accepts(id) {
        return Ok(None);
    }
    let path = dir.join(peer_file(id));
    let modes = Modes::read(&path)?;
    Ok(Some(Profile {
        path,
        settings,
        modes,
    }))
}

fn display_key(name: &str) -> ResultType<String> {
    let display = CGDisplay::new(name.parse()?);
    let serial = display.serial_number();
    let instance = if serial == 0 {
        display.unit_number()
    } else {
        serial
    };
    Ok(format!(
        "{}-{}-{instance}",
        display.vendor_number(),
        display.model_number()
    ))
}

// CoreGraphics reports logical sizes even when the video service changes its
// capture scale as monitors are subscribed or unsubscribed.
fn apply(name: &str, target: Size) -> ResultType<()> {
    let mode = platform::current_resolution(name)?;
    let before = (mode.width, mode.height);
    if target != before {
        hbb_common::anyhow::ensure!(target.0 > 0 && target.1 > 0, "Invalid display size");
        platform::change_resolution(name, target.0 as _, target.1 as _)?;
        // The existing restore table keeps the first original across reconnects.
        display_service::set_last_changed_resolution(name, before, target);
    }
    Ok(())
}

impl Profile {
    fn target(&self, key: &str) -> Size {
        self.modes
            .0
            .get(key)
            .copied()
            .unwrap_or(self.settings.default_size)
    }

    fn apply_all(&self) -> ResultType<()> {
        for display in display_service::try_get_displays()? {
            if !display.is_online() {
                continue;
            }
            let name = display.name();
            let key = display_key(&name)?;
            let target = self.target(&key);
            if let Err(e) = apply(&name, target) {
                log::warn!("Cannot apply display profile to {name}: {e}");
            }
        }
        Ok(())
    }
}

struct Active {
    id: i32,
    profile: Profile,
    pending: Option<mpsc::Sender<()>>,
}

static ACTIVE: Mutex<Option<Active>> = Mutex::new(None);

fn is_ios(platform: &str) -> bool {
    // whoami 1.6.0 formats its iOS target as Platform::Unknown("iOS").
    matches!(platform, "iOS" | "iPadOS" | "Unknown: iOS")
}

pub(super) async fn connect(conn: &mut Connection<'_>) {
    let id = conn.inner.id;
    let view_only = conn
        .options_in_login
        .as_ref()
        .is_some_and(|o| o.disable_keyboard.enum_value() == Ok(BoolOption::Yes));
    let peer = (conn.peer_keyboard_enabled() && !view_only && is_ios(&conn.lr.my_platform))
        .then(|| conn.lr.my_id.clone());
    if peer.is_none() && ACTIVE.lock().unwrap().is_none() {
        return;
    }
    if let Err(e) = tokio::task::spawn_blocking(move || begin(id, peer)).await {
        log::error!("Display profile task failed: {e}");
    }
}

fn begin(id: i32, peer: Option<String>) {
    let mut active = ACTIVE.lock().unwrap();
    {
        let conns = AUTHED_CONNS.lock().unwrap();
        if !conns
            .iter()
            .any(|c| c.conn_id == id && c.conn_type == AuthConnType::Remote)
        {
            return;
        }
        // A second controller must not reset a live desktop.
        if conns
            .iter()
            .any(|c| c.conn_id != id && c.conn_type == AuthConnType::Remote)
        {
            // A reconnect can arrive before the replaced connection times out.
            if let (Some(a), Some(peer)) = (active.as_mut(), peer.as_ref()) {
                if a.profile.path.ends_with(peer_file(peer)) && id > a.id {
                    a.id = id;
                    a.pending = None;
                }
            }
            return;
        }
    }
    let next = peer.and_then(
        |peer| match load(&Config::path("display-profiles"), &peer) {
            Ok(profile) => profile,
            Err(e) => {
                log::warn!("Cannot read display profile: {e}");
                None
            }
        },
    );
    // Taking the previous profile cancels its restore worker.
    if let Some(previous) = active.take() {
        if next.as_ref().map(|p| &p.path) != Some(&previous.profile.path) {
            display_service::restore_resolutions();
        }
    }
    if let Some(profile) = next {
        log::info!("Applying iOS display profile");
        if let Err(e) = profile.apply_all() {
            log::warn!("Cannot enumerate profile displays: {e}");
        }
        *active = Some(Active {
            id,
            profile,
            pending: None,
        });
    }
}

pub(super) fn manages(id: i32) -> bool {
    ACTIVE.lock().unwrap().as_ref().is_some_and(|a| a.id == id)
}

pub(super) fn change(id: i32, name: &str, target: Size) -> bool {
    let mut active = ACTIVE.lock().unwrap();
    let Some(a) = active.as_mut().filter(|a| a.id == id) else {
        return false;
    };
    let profile = &mut a.profile;
    if let Err(e) = apply(name, target).and_then(|_| {
        profile
            .modes
            .remember(&profile.path, display_key(name)?, target)
    }) {
        hbb_common::throttled_log!(
            std::time::Duration::from_secs(10),
            warn,
            "Cannot change or save display profile: {e}"
        );
    }
    true
}

// The connection's Tokio runtime can exit before the grace period ends.
// Dropping the only sender cancels the timer, including on rapid reconnects.
fn defer(
    delay: Duration,
    restore: impl FnOnce() + Send + 'static,
) -> std::io::Result<mpsc::Sender<()>> {
    let (tx, rx) = mpsc::channel();
    std::thread::Builder::new()
        .name("display-restore".into())
        .spawn(move || {
            if rx.recv_timeout(delay) == Err(mpsc::RecvTimeoutError::Timeout) {
                restore();
            }
        })?;
    Ok(tx)
}

fn expire(id: i32) {
    let mut active = ACTIVE.lock().unwrap();
    if active
        .as_ref()
        .is_some_and(|a| a.id == id && a.pending.is_some())
        && !remote_connected()
    {
        *active = None;
        display_service::restore_resolutions();
    }
}

pub(super) fn disconnect(id: i32) {
    let mut active = ACTIVE.lock().unwrap();
    if remote_connected() {
        return;
    }
    if let Some(a) = active.as_mut() {
        let delay = Duration::from_secs(a.profile.settings.restore_seconds.min(300));
        if !delay.is_zero() {
            match defer(delay, move || expire(id)) {
                Ok(tx) => {
                    log::info!("Deferring desktop resolution restore for {delay:?}");
                    a.id = id;
                    a.pending = Some(tx);
                    return;
                }
                Err(e) => log::warn!("Cannot defer display restore: {e}"),
            }
        }
    }
    *active = None;
    display_service::restore_resolutions();
}

fn remote_connected() -> bool {
    AUTHED_CONNS
        .lock()
        .unwrap()
        .iter()
        .any(|c| c.conn_type == AuthConnType::Remote)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ios_modes_survive_reconnect_by_peer_and_monitor() {
        let dir = std::env::temp_dir().join(uuid::Uuid::new_v4().to_string());
        fs::create_dir(&dir).unwrap();
        assert!(load(&dir, "tablet").unwrap().is_none());
        fs::write(
            dir.join("ios.json"),
            r#"{"default_size":[1280,960],"restore_seconds":30}"#,
        )
        .unwrap();
        let mut first = load(&dir, "tablet").unwrap().unwrap();
        assert_eq!(first.target("left"), (1280, 960));
        first
            .modes
            .remember(&first.path, "left".into(), (1600, 1200))
            .unwrap();
        first
            .modes
            .remember(&first.path, "right".into(), (1024, 768))
            .unwrap();
        let next = load(&dir, "tablet").unwrap().unwrap();
        assert_eq!(next.target("right"), (1024, 768));
        assert_eq!(next.target("left"), (1600, 1200));
        assert_eq!(next.target("middle"), (1280, 960));
        assert_eq!(
            load(&dir, "other").unwrap().unwrap().target("left"),
            (1280, 960)
        );
        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn cancelled_restore_does_not_fire_and_final_disconnect_restores() {
        let (tx, rx) = mpsc::channel();
        let timer = defer(Duration::from_secs(30), move || tx.send(()).unwrap()).unwrap();
        drop(timer);
        assert_eq!(
            rx.recv_timeout(Duration::from_secs(3)),
            Err(mpsc::RecvTimeoutError::Disconnected)
        );
        let (tx, rx) = mpsc::channel();
        let _timer = defer(Duration::from_millis(10), move || tx.send(()).unwrap()).unwrap();
        rx.recv_timeout(Duration::from_secs(3)).unwrap();
    }

    #[test]
    fn profiles_are_opt_in_and_restrictable() {
        assert!(is_ios(
            &hbb_common::whoami::Platform::Unknown("iOS".into()).to_string()
        ));
        assert!(is_ios("iOS"));
        assert!(is_ios("iPadOS"));
        assert!(!is_ios("macOS"));
        let settings: Settings = serde_json::from_str(
            r#"{"default_size":[1280,960],"restore_seconds":30,"peer_ids":["tablet"]}"#,
        )
        .unwrap();
        assert!(settings.accepts("tablet"));
        assert!(!settings.accepts("phone"));
        assert!(!settings.accepts(""));
    }
}

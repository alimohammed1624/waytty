//! `--desktop gnome`: GNOME Shell has no nested mode that works inside a
//! wl_shm-only compositor, so instead of hosting it, waytty runs it headless
//! and acts as a remote-desktop viewer:
//!
//! - The child is `dbus-run-session` with a private PipeWire, WirePlumber and
//!   `gnome-shell --headless`, in a private XDG_RUNTIME_DIR and with private
//!   dconf settings (no lock screen, no idle, no suspend).
//! - waytty connects to that private bus, creates an
//!   `org.gnome.Mutter.RemoteDesktop` session with a linked ScreenCast
//!   `RecordVirtual` stream (a virtual monitor the size of the terminal), and
//!   consumes its frames over PipeWire as shared-memory BGRx buffers.
//! - Frames go through the same terminal backend as the Smithay compositor;
//!   damage comes from PipeWire's damage metadata, refined by diffing tiles.
//! - Terminal keys go to `NotifyKeyboardKeycode` as evdev codes, so GNOME's
//!   own keymap and modifier handling apply; the mouse goes to the absolute
//!   pointer, button and discrete axis calls.

use std::cell::RefCell;
use std::collections::HashMap;
use std::ffi::OsString;
use std::io::Read;
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd, RawFd};
use std::os::unix::fs::DirBuilderExt;
use std::os::unix::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::rc::Rc;
use std::time::{Duration, Instant};

use anyhow::{Context, bail};
use pipewire as pw;
use pw::spa;
use smithay::reexports::calloop::{
    EventLoop, Interest, LoopHandle, Mode as CMode, PostAction, RegistrationToken,
    channel::{self, Channel, Sender},
    generic::Generic,
    signals::Signals,
    timer::{TimeoutAction, Timer},
};
use spa::pod::{ChoiceValue, Object, Pod, Property, Value};
use spa::utils::{Choice, ChoiceEnum, ChoiceFlags, Fraction, Id, Rectangle, SpaTypes};
use zbus::blocking::Proxy;
use zbus::zvariant::{OwnedObjectPath, Value as DValue};

use crate::backend::TermBackend;
use crate::guest::{self, Core, Guest};
use crate::keymap::evdev;
use crate::kitty::Rect;
use crate::parser::{MouseAction, MouseButton, ScrollDir};
use crate::session::{self, Launch};

pub const REQUIRED_PROGRAMS: &[&str] = &["dbus-run-session", "gnome-shell", "pipewire", "wireplumber", "dconf"];

const RD: &str = "org.gnome.Mutter.RemoteDesktop";
const RD_SESSION: &str = "org.gnome.Mutter.RemoteDesktop.Session";
const SC: &str = "org.gnome.Mutter.ScreenCast";
const SC_SESSION: &str = "org.gnome.Mutter.ScreenCast.Session";
const SC_STREAM: &str = "org.gnome.Mutter.ScreenCast.Stream";

/// How long GNOME Shell may take to offer its remote-desktop API.
const STARTUP_TIMEOUT: Duration = Duration::from_secs(90);
/// Coalesce terminal resizes before resizing the virtual monitor.
const RESIZE_DELAY: Duration = Duration::from_millis(250);
/// Tile size for diffing frames.
const TILE: u32 = 32;
/// File descriptor through which the child reports its D-Bus address.
const ADDR_FD: RawFd = 3;
/// Logind rejects this session id, so GNOME Shell attaches to no logind
/// session (see `prepare`).
const NO_SESSION_ID: &str = "waytty-no-session";

/// Runs inside the private `dbus-run-session`: PipeWire, WirePlumber, then
/// GNOME Shell. PipeWire and WirePlumber always get waytty's own config and
/// state dirs ($WAYTTY_PW_HOME), so even without isolation they never read
/// or write the user's audio setup. The bus address goes to waytty through
/// fd 3.
const SCRIPT: &str = r#"
pw() { XDG_CONFIG_HOME="$WAYTTY_PW_HOME/config" XDG_STATE_HOME="$WAYTTY_PW_HOME/state" "$@" 3>&- & }
pw pipewire
i=0
while [ ! -S "$XDG_RUNTIME_DIR/pipewire-0" ] && [ $i -lt 100 ]; do sleep 0.05; i=$((i+1)); done
pw wireplumber
printf '%s\n' "$DBUS_SESSION_BUS_ADDRESS" >&3
exec 3>&-
exec gnome-shell --headless --wayland --no-x11
"#;

pub struct Options {
    pub xkb_layout: String,
    pub xkb_variant: String,
    pub xkb_options: Option<String>,
    pub max_fps: u32,
    /// The session has private XDG dirs (the default).
    pub isolate: bool,
}

pub fn argv() -> Vec<OsString> {
    ["dbus-run-session", "--", "sh", "-c", SCRIPT, "waytty-gnome"].iter().map(OsString::from).collect()
}

/// Settings for the nested session, as a dconf keyfile. The safety keys are
/// locked (see `LOCKED`). When isolated, it also has defaults the user may
/// change (keymap, animations, no welcome dialog); without isolation the
/// user's own settings apply instead.
fn dconf_keyfile(opts: &Options) -> String {
    // XKB names are plain identifiers; keep anything else out of the keyfile.
    let clean = |s: &str| s.chars().filter(|c| c.is_ascii_alphanumeric() || "_-:()".contains(*c)).collect::<String>();
    let mut layout = clean(&opts.xkb_layout);
    if !opts.xkb_variant.is_empty() {
        layout = format!("{layout}+{}", clean(&opts.xkb_variant));
    }
    let xkb_options = opts
        .xkb_options
        .as_deref()
        .unwrap_or("")
        .split(',')
        .map(clean)
        .filter(|o| !o.is_empty())
        .map(|o| format!("'{o}'"))
        .collect::<Vec<_>>()
        .join(", ");
    let safety = "[org/gnome/desktop/screensaver]
lock-enabled=false
ubuntu-lock-on-suspend=false
idle-activation-enabled=false

[org/gnome/desktop/lockdown]
disable-lock-screen=true
disable-log-out=true
disable-user-switching=true

[org/gnome/desktop/session]
idle-delay=uint32 0

[org/gnome/settings-daemon/plugins/power]
sleep-inactive-ac-type='nothing'
sleep-inactive-battery-type='nothing'
idle-dim=false
power-button-action='nothing'
";
    if !opts.isolate {
        return safety.to_string();
    }
    format!(
        "{safety}
[org/gnome/desktop/input-sources]
sources=[('xkb', '{layout}')]
xkb-options=@as [{xkb_options}]

[org/gnome/desktop/interface]
enable-animations=false

[org/gnome/shell]
welcome-dialog-last-shown-version='999'
"
    )
}

const LOCKED: &[&str] = &[
    "/org/gnome/desktop/screensaver/lock-enabled",
    "/org/gnome/desktop/screensaver/ubuntu-lock-on-suspend",
    "/org/gnome/desktop/screensaver/idle-activation-enabled",
    "/org/gnome/desktop/lockdown/disable-lock-screen",
    "/org/gnome/desktop/lockdown/disable-log-out",
    "/org/gnome/desktop/lockdown/disable-user-switching",
    "/org/gnome/desktop/session/idle-delay",
    "/org/gnome/settings-daemon/plugins/power/sleep-inactive-ac-type",
    "/org/gnome/settings-daemon/plugins/power/sleep-inactive-battery-type",
    "/org/gnome/settings-daemon/plugins/power/power-button-action",
];

/// WirePlumber without hardware monitors: no ALSA, Bluetooth or cameras, so
/// it never touches the machine's devices and screencasts stay in shm.
const WIREPLUMBER_CONF: &str = "wireplumber.profiles = {
  main = {
    hardware.audio = disabled
    hardware.bluetooth = disabled
    hardware.video-capture = disabled
  }
}
";

/// Set up the private runtime dir, dconf database and WirePlumber config,
/// and the environment for the child. Returns the runtime dir, which the
/// caller removes on exit.
///
/// About logind: GNOME Shell looks up "its" logind session to show the lock
/// screen state (SetLockedHint), take sleep inhibitors and follow Lock /
/// Unlock requests. With XDG_SESSION_ID unset it asks logind for the
/// caller's session, which is the user's real session (or their SSH
/// session). We set XDG_SESSION_ID to an id logind rejects, so the nested
/// shell has no logind session at all and can't change the real one.
pub fn prepare(launch: &mut Launch, opts: &Options) -> anyhow::Result<PathBuf> {
    let base = std::env::var_os("XDG_RUNTIME_DIR").context("XDG_RUNTIME_DIR is not set")?;
    let rt = PathBuf::from(base).join(format!("waytty-gnome-{}", std::process::id()));
    std::fs::DirBuilder::new()
        .mode(0o700)
        .create(&rt)
        .with_context(|| format!("creating {}", rt.display()))?;
    match configure(launch, opts, &rt) {
        Ok(()) => Ok(rt),
        Err(e) => {
            let _ = std::fs::remove_dir_all(&rt);
            Err(e)
        }
    }
}

fn configure(launch: &mut Launch, opts: &Options, rt: &Path) -> anyhow::Result<()> {
    let pw_home = session::state_dir()?.join("gnome-pipewire");
    let wp = pw_home.join("config/wireplumber/wireplumber.conf.d");
    session::private_dir(&wp)?;
    session::private_dir(&pw_home.join("state"))?;
    std::fs::write(wp.join("90-waytty.conf"), WIREPLUMBER_CONF).context("writing the WirePlumber config")?;

    let dir = session::state_dir()?.join("gnome-dconf");
    let keyfiles = dir.join("keyfiles");
    session::private_dir(&keyfiles.join("locks"))?;
    std::fs::write(keyfiles.join("00-waytty"), dconf_keyfile(opts)).context("writing dconf keyfile")?;
    std::fs::write(keyfiles.join("locks/00-waytty"), LOCKED.join("\n") + "\n").context("writing dconf locks")?;
    let db = dir.join("db");
    let out = Command::new("dconf")
        .arg("compile")
        .arg(&db)
        .arg(&keyfiles)
        .env_remove("DBUS_SESSION_BUS_ADDRESS")
        .output()
        .context("running dconf compile")?;
    if !out.status.success() {
        bail!("dconf compile failed: {}", String::from_utf8_lossy(&out.stderr).trim());
    }
    // The user database is $XDG_CONFIG_HOME/dconf/user (isolated, or the
    // user's own with --no-isolate); the waytty database below it supplies
    // and locks the settings above.
    let profile = dir.join("profile");
    std::fs::write(&profile, format!("user-db:user\nfile-db:{}\n", db.display())).context("writing dconf profile")?;

    for (k, v) in [
        ("XDG_RUNTIME_DIR", rt.as_os_str()),
        ("WAYTTY_PW_HOME", pw_home.as_os_str()),
        ("DCONF_PROFILE", profile.as_os_str()),
        ("XDG_SESSION_ID", NO_SESSION_ID.as_ref()),
        ("XDG_SESSION_TYPE", "wayland".as_ref()),
        ("XDG_SESSION_CLASS", "user".as_ref()),
        ("XDG_CURRENT_DESKTOP", "GNOME".as_ref()),
        ("XDG_SESSION_DESKTOP", "gnome".as_ref()),
        ("DESKTOP_SESSION", "gnome".as_ref()),
    ] {
        launch.env.push((k.into(), v.to_owned()));
    }
    tracing::info!(isolate = opts.isolate, "GNOME runtime dir {}", rt.display());
    Ok(())
}

/// Remove the runtime dir, first unmounting FUSE filesystems that portal and
/// gvfs daemons may have left there.
pub fn remove_runtime_dir(dir: &Path) {
    if let Ok(mounts) = std::fs::read_to_string("/proc/self/mountinfo") {
        for line in mounts.lines() {
            let Some(mp) = line.split(' ').nth(4) else { continue };
            let mp = mp.replace("\\040", " ");
            if Path::new(&mp).starts_with(dir) {
                for prog in ["fusermount3", "fusermount"] {
                    let ok = Command::new(prog)
                        .args(["-u", "-z", &mp])
                        .stdout(std::process::Stdio::null())
                        .stderr(std::process::Stdio::null())
                        .status()
                        .is_ok_and(|s| s.success());
                    if ok {
                        break;
                    }
                }
            }
        }
    }
    if let Err(e) = std::fs::remove_dir_all(dir) {
        tracing::warn!("removing {}: {e}", dir.display());
    }
}

// --- D-Bus -------------------------------------------------------------------

/// The remote-desktop session, once GNOME is up.
struct Remote {
    session: Proxy<'static>,
    stream_path: OwnedObjectPath,
    node_id: u32,
}

enum Msg {
    Ready(Remote),
    Failed(String),
    Closed,
}

fn read_address(fd: OwnedFd, deadline: Instant) -> anyhow::Result<String> {
    let mut file = std::fs::File::from(fd);
    let mut buf = Vec::new();
    loop {
        if let Some(end) = buf.iter().position(|&c| c == b'\n') {
            return Ok(String::from_utf8_lossy(&buf[..end]).into_owned());
        }
        let left = deadline.saturating_duration_since(Instant::now());
        if left.is_zero() {
            bail!("GNOME's D-Bus session did not start");
        }
        let mut pfd = libc::pollfd { fd: file.as_raw_fd(), events: libc::POLLIN, revents: 0 };
        if unsafe { libc::poll(&mut pfd, 1, left.as_millis().min(1000) as i32) } <= 0 {
            continue;
        }
        let mut chunk = [0u8; 512];
        match file.read(&mut chunk) {
            Ok(0) => bail!("the GNOME session exited before its D-Bus session started"),
            Ok(n) => buf.extend_from_slice(&chunk[..n]),
            Err(e) if e.kind() == std::io::ErrorKind::Interrupted => {}
            Err(e) => return Err(e.into()),
        }
    }
}

/// Connect to the private bus, wait for GNOME Shell, and start a remote
/// desktop session with a virtual-monitor screencast.
fn connect(addr_fd: OwnedFd, tx: &Sender<Msg>) -> anyhow::Result<Proxy<'static>> {
    let deadline = Instant::now() + STARTUP_TIMEOUT;
    let addr = read_address(addr_fd, deadline)?;
    if addr.is_empty() {
        bail!("the GNOME session has no D-Bus address");
    }
    let conn = zbus::blocking::connection::Builder::address(addr.as_str())?
        .method_timeout(Duration::from_secs(20))
        .build()
        .context("connecting to GNOME's D-Bus session")?;
    let dbus = zbus::blocking::fdo::DBusProxy::new(&conn)?;
    loop {
        let has = |n: &'static str| dbus.name_has_owner(n.try_into().unwrap()).unwrap_or(false);
        if has(RD) && has(SC) {
            break;
        }
        if Instant::now() > deadline {
            bail!("GNOME Shell did not offer its remote desktop API within {STARTUP_TIMEOUT:?}");
        }
        std::thread::sleep(Duration::from_millis(100));
    }
    tracing::info!("GNOME Shell is up");

    let rd = Proxy::new(&conn, RD, "/org/gnome/Mutter/RemoteDesktop", RD)?;
    let rd_path: OwnedObjectPath = rd.call("CreateSession", &()).context("RemoteDesktop.CreateSession")?;
    let session = Proxy::new_owned(conn.clone(), RD, rd_path, RD_SESSION)?;
    let session_id: String = session.get_property("SessionId")?;

    let sc = Proxy::new(&conn, SC, "/org/gnome/Mutter/ScreenCast", SC)?;
    let props: HashMap<&str, DValue> = HashMap::from([("remote-desktop-session-id", session_id.into())]);
    let sc_path: OwnedObjectPath = sc.call("CreateSession", &(props,)).context("ScreenCast.CreateSession")?;
    let sc_session = Proxy::new_owned(conn.clone(), SC, sc_path, SC_SESSION)?;
    // Cursor mode 0 (hidden): the terminal's own mouse pointer is the
    // cursor, so it moves without a round trip and costs no frames.
    let props: HashMap<&str, DValue> =
        HashMap::from([("cursor-mode", DValue::U32(0)), ("is-platform", DValue::Bool(true))]);
    let stream_path: OwnedObjectPath = sc_session.call("RecordVirtual", &(props,)).context("ScreenCast.RecordVirtual")?;
    let stream = Proxy::new_owned(conn.clone(), SC, stream_path.clone(), SC_STREAM)?;
    let mut added = stream.receive_signal("PipeWireStreamAdded")?;
    let closed = session.receive_signal("Closed")?;
    session.call::<_, _, ()>("Start", &()).context("RemoteDesktop.Session.Start")?;
    let msg = added.next().context("GNOME closed the connection before the stream started")?;
    let (node_id,): (u32,) = msg.body().deserialize()?;
    tracing::info!(node_id, "screencast stream ready");

    let _ = tx.send(Msg::Ready(Remote { session: session.clone(), stream_path, node_id }));
    // Watch for the session closing (e.g. GNOME Shell restarting).
    let tx = tx.clone();
    std::thread::spawn(move || {
        if closed.into_iter().next().is_some() {
            let _ = tx.send(Msg::Closed);
        }
    });
    Ok(session)
}

// --- PipeWire ----------------------------------------------------------------

/// The latest frame, kept up to date by the stream's process callback.
#[derive(Default)]
struct Frames {
    size: (u32, u32),
    buf: Vec<u32>,
    damage: Vec<Rect>,
    /// New damage since the last check.
    fresh: bool,
    error: Option<String>,
    received: u64,
    with_damage_meta: u64,
}

impl Frames {
    fn set_size(&mut self, w: u32, h: u32) {
        if (w, h) != self.size {
            tracing::info!("stream format {w}x{h}");
            self.size = (w, h);
            self.buf = vec![0; w as usize * h as usize];
            self.damage.clear();
        }
    }
}

/// Copy the parts of `area` that differ between `src` and `dst`, tile by
/// tile, and add them to `out` (adjacent changed tiles in a row of tiles
/// become one rectangle).
fn diff_copy(dst: &mut [u32], dst_stride: usize, src: &[u32], src_stride: usize, area: Rect, out: &mut Vec<Rect>) {
    let (x_end, y_end) = (area.x + area.w, area.y + area.h);
    let mut ty = area.y;
    while ty < y_end {
        let th = TILE.min(y_end - ty);
        let mut run: Option<(u32, u32)> = None;
        let mut tx = area.x;
        while tx < x_end {
            let tw = TILE.min(x_end - tx);
            let (x0, x1) = (tx as usize, (tx + tw) as usize);
            let row = |y: u32, stride: usize| y as usize * stride;
            let changed =
                (ty..ty + th).any(|y| src[row(y, src_stride) + x0..row(y, src_stride) + x1] != dst[row(y, dst_stride) + x0..row(y, dst_stride) + x1]);
            if changed {
                for y in ty..ty + th {
                    let (s, d) = (row(y, src_stride), row(y, dst_stride));
                    dst[d + x0..d + x1].copy_from_slice(&src[s + x0..s + x1]);
                }
                run = match run {
                    Some((a, b)) if b == tx => Some((a, tx + tw)),
                    Some((a, b)) => {
                        out.push(Rect::new(a, ty, b - a, th));
                        Some((tx, tx + tw))
                    }
                    None => Some((tx, tx + tw)),
                };
            }
            tx += tw;
        }
        if let Some((a, b)) = run {
            out.push(Rect::new(a, ty, b - a, th));
        }
        ty += th;
    }
}

/// Take one buffer from the stream into `f`.
///
/// # Safety
/// `raw` must be a buffer just dequeued from a stream with mapped buffers.
unsafe fn take_buffer(raw: *mut pw::sys::pw_buffer, f: &mut Frames) {
    use spa::sys;
    unsafe {
        let buf = (*raw).buffer;
        if buf.is_null() || (*buf).n_datas < 1 {
            return;
        }
        let hdr = sys::spa_buffer_find_meta_data(buf, sys::SPA_META_Header, size_of::<sys::spa_meta_header>())
            as *const sys::spa_meta_header;
        if !hdr.is_null() && (*hdr).flags & sys::SPA_META_HEADER_FLAG_CORRUPTED != 0 {
            return;
        }
        let d = &*(*buf).datas;
        if d.chunk.is_null() {
            return;
        }
        let chunk = &*d.chunk;
        if chunk.size == 0 || chunk.flags & sys::SPA_CHUNK_FLAG_CORRUPTED as i32 != 0 {
            return; // e.g. a cursor-only update
        }
        let (w, h) = f.size;
        if w == 0 || h == 0 {
            return;
        }
        if d.data.is_null() {
            f.error.get_or_insert_with(|| "GNOME sent a buffer waytty can't map (not shared memory)".into());
            return;
        }
        let stride = if chunk.stride > 0 { chunk.stride as usize } else { w as usize * 4 };
        let offset = chunk.offset as usize;
        let need = offset + stride * (h as usize - 1) + w as usize * 4;
        let base = (d.data as *const u8).add(offset);
        if need > d.maxsize as usize || !stride.is_multiple_of(4) || !(base as usize).is_multiple_of(4) || stride < w as usize * 4 {
            tracing::warn!(stride, offset, maxsize = d.maxsize, "ignoring a malformed buffer");
            return;
        }
        let src_stride = stride / 4;
        let src = std::slice::from_raw_parts(base as *const u32, src_stride * (h as usize - 1) + w as usize);

        let mut areas = Vec::new();
        let meta = sys::spa_buffer_find_meta(buf, sys::SPA_META_VideoDamage);
        if !meta.is_null() && !(*meta).data.is_null() {
            f.with_damage_meta += 1;
            let n = (*meta).size as usize / size_of::<sys::spa_meta_region>();
            let regions = (*meta).data as *const sys::spa_meta_region;
            for i in 0..n {
                let r = &(*regions.add(i)).region;
                if r.size.width == 0 || r.size.height == 0 {
                    break;
                }
                let x0 = r.position.x.clamp(0, w as i32) as u32;
                let y0 = r.position.y.clamp(0, h as i32) as u32;
                let x1 = (r.position.x as i64 + r.size.width as i64).clamp(0, w as i64) as u32;
                let y1 = (r.position.y as i64 + r.size.height as i64).clamp(0, h as i64) as u32;
                if x1 > x0 && y1 > y0 {
                    areas.push(Rect::new(x0, y0, x1 - x0, y1 - y0));
                }
            }
        }
        if areas.is_empty() {
            areas.push(Rect::new(0, 0, w, h));
        }
        f.received += 1;
        let before = f.damage.len();
        for a in areas {
            diff_copy(&mut f.buf, w as usize, src, src_stride, a, &mut f.damage);
        }
        if f.damage.len() > before {
            f.fresh = true;
        }
    }
}

fn pod_bytes(obj: Object) -> Vec<u8> {
    spa::pod::serialize::PodSerializer::serialize(std::io::Cursor::new(Vec::new()), &Value::Object(obj))
        .expect("serializing a pod")
        .0
        .into_inner()
}

/// The formats we accept: 32-bit BGRx/BGRA of the given size, at most
/// `max_fps` frames per second. No modifiers, so GNOME uses shared memory.
fn format_pod(size: (u32, u32), max_fps: u32) -> Vec<u8> {
    use spa::param::format::{FormatProperties as F, MediaSubtype, MediaType};
    use spa::param::video::VideoFormat;
    let prop = |k: F, v: Value| Property::new(k.as_raw(), v);
    let fps = Fraction { num: max_fps, denom: 1 };
    pod_bytes(Object {
        type_: SpaTypes::ObjectParamFormat.as_raw(),
        id: spa::param::ParamType::EnumFormat.as_raw(),
        properties: vec![
            prop(F::MediaType, Value::Id(Id(MediaType::Video.as_raw()))),
            prop(F::MediaSubtype, Value::Id(Id(MediaSubtype::Raw.as_raw()))),
            prop(
                F::VideoFormat,
                Value::Choice(ChoiceValue::Id(Choice(
                    ChoiceFlags::empty(),
                    ChoiceEnum::Enum {
                        default: Id(VideoFormat::BGRx.as_raw()),
                        alternatives: vec![Id(VideoFormat::BGRx.as_raw()), Id(VideoFormat::BGRA.as_raw())],
                    },
                ))),
            ),
            prop(F::VideoSize, Value::Rectangle(Rectangle { width: size.0, height: size.1 })),
            prop(F::VideoFramerate, Value::Fraction(Fraction { num: 0, denom: 1 })),
            prop(
                F::VideoMaxFramerate,
                Value::Choice(ChoiceValue::Fraction(Choice(
                    ChoiceFlags::empty(),
                    ChoiceEnum::Range { default: fps, min: Fraction { num: 1, denom: 1 }, max: fps },
                ))),
            ),
        ],
    })
}

/// Buffer and metadata parameters: shared-memory buffers, with a header and
/// up to 16 damage rectangles per buffer.
fn buffer_pods() -> Vec<Vec<u8>> {
    use spa::sys;
    let region = size_of::<sys::spa_meta_region>() as i32;
    let meta = |kind: u32, size: Value| {
        pod_bytes(Object {
            type_: SpaTypes::ObjectParamMeta.as_raw(),
            id: spa::param::ParamType::Meta.as_raw(),
            properties: vec![Property::new(sys::SPA_PARAM_META_type, Value::Id(Id(kind))), Property::new(sys::SPA_PARAM_META_size, size)],
        })
    };
    vec![
        pod_bytes(Object {
            type_: SpaTypes::ObjectParamBuffers.as_raw(),
            id: spa::param::ParamType::Buffers.as_raw(),
            properties: vec![
                Property::new(
                    sys::SPA_PARAM_BUFFERS_buffers,
                    Value::Choice(ChoiceValue::Int(Choice(ChoiceFlags::empty(), ChoiceEnum::Range { default: 4, min: 2, max: 8 }))),
                ),
                Property::new(sys::SPA_PARAM_BUFFERS_dataType, Value::Int(1 << sys::SPA_DATA_MemFd)),
            ],
        }),
        meta(sys::SPA_META_Header, Value::Int(size_of::<sys::spa_meta_header>() as i32)),
        meta(
            sys::SPA_META_VideoDamage,
            Value::Choice(ChoiceValue::Int(Choice(
                ChoiceFlags::empty(),
                ChoiceEnum::Range { default: region * 16, min: region, max: region * 16 },
            ))),
        ),
    ]
}

/// The PipeWire side. Field order is drop order.
struct Pw {
    _listener: Listener,
    stream: pw::stream::StreamRc,
    _context: pw::context::ContextRc,
    mainloop: pw::main_loop::MainLoopRc,
    source: RegistrationToken,
}

type Listener = pw::stream::StreamListener<Rc<RefCell<Frames>>>;

fn start_stream(
    rt: &Path,
    node_id: u32,
    size: (u32, u32),
    max_fps: u32,
    frames: Rc<RefCell<Frames>>,
) -> anyhow::Result<(pw::main_loop::MainLoopRc, pw::context::ContextRc, pw::stream::StreamRc, Listener)> {
    let mainloop = pw::main_loop::MainLoopRc::new(None)?;
    let context = pw::context::ContextRc::new(&mainloop, None)?;
    let socket = rt.join("pipewire-0");
    let core = context
        .connect_rc(Some(pw::properties::properties! { *pw::keys::REMOTE_NAME => socket.to_string_lossy().as_ref() }))
        .context("connecting to GNOME's PipeWire")?;
    let stream = pw::stream::StreamRc::new(
        core,
        "waytty",
        pw::properties::properties! {
            *pw::keys::MEDIA_TYPE => "Video",
            *pw::keys::MEDIA_CATEGORY => "Capture",
            *pw::keys::MEDIA_ROLE => "Screen",
        },
    )?;
    let listener = stream
        .add_local_listener_with_user_data(frames)
        .state_changed(|_, f, old, new| {
            tracing::info!("stream state {old:?} -> {new:?}");
            if let pw::stream::StreamState::Error(e) = new {
                f.borrow_mut().error.get_or_insert(format!("screencast stream failed: {e}"));
            }
        })
        .param_changed(|stream, f, id, param| {
            let Some(param) = param else { return };
            if id != spa::param::ParamType::Format.as_raw() {
                return;
            }
            let mut info = spa::param::video::VideoInfoRaw::default();
            if info.parse(param).is_err() {
                return;
            }
            use spa::param::video::VideoFormat;
            if !matches!(info.format(), VideoFormat::BGRx | VideoFormat::BGRA) {
                f.borrow_mut().error.get_or_insert(format!("unexpected stream format {:?}", info.format()));
                return;
            }
            f.borrow_mut().set_size(info.size().width, info.size().height);
            let bytes = buffer_pods();
            let mut pods: Vec<&Pod> = bytes.iter().filter_map(|b| Pod::from_bytes(b)).collect();
            if let Err(e) = stream.update_params(&mut pods) {
                tracing::warn!("setting buffer params: {e}");
            }
        })
        .process(|stream, f| {
            let mut f = f.borrow_mut();
            loop {
                let raw = unsafe { stream.dequeue_raw_buffer() };
                if raw.is_null() {
                    break;
                }
                unsafe {
                    take_buffer(raw, &mut f);
                    stream.queue_raw_buffer(raw);
                }
            }
        })
        .register()?;
    let format = format_pod(size, max_fps);
    stream.connect(
        spa::utils::Direction::Input,
        Some(node_id),
        pw::stream::StreamFlags::AUTOCONNECT | pw::stream::StreamFlags::MAP_BUFFERS,
        &mut [Pod::from_bytes(&format).context("format pod")?],
    )?;
    Ok((mainloop, context, stream, listener))
}

// --- The guest ---------------------------------------------------------------

pub struct Gnome {
    core: Core,
    loop_handle: LoopHandle<'static, Gnome>,
    max_fps: u32,
    runtime_dir: PathBuf,
    tx: Sender<Msg>,
    addr_read: Option<OwnedFd>,
    addr_write: Option<OwnedFd>,
    remote: Option<Remote>,
    pw: Option<Pw>,
    frames: Rc<RefCell<Frames>>,
    resize_timer: Option<RegistrationToken>,
    pointer: Option<(f64, f64)>,
    /// The pointer was moved out of the hot corner (see `init_pointer`).
    pointer_moved_out: bool,
    call_failed: bool,
}

impl Gnome {
    fn on_msg(&mut self, msg: Msg) {
        match msg {
            Msg::Ready(remote) => {
                let size = self.core.term.size;
                let frames = self.frames.clone();
                match start_stream(&self.runtime_dir, remote.node_id, size, self.max_fps, frames) {
                    Ok((mainloop, context, stream, listener)) => {
                        let fd = match mainloop.loop_().fd().try_clone_to_owned() {
                            Ok(fd) => fd,
                            Err(e) => return self.core.fail(format!("PipeWire loop fd: {e}")),
                        };
                        let source = self.loop_handle.insert_source(
                            Generic::new(fd, Interest::READ, CMode::Level),
                            |_, _, g: &mut Gnome| {
                                g.dispatch_pw();
                                Ok(PostAction::Continue)
                            },
                        );
                        match source {
                            Ok(source) => {
                                self.pw = Some(Pw { _listener: listener, stream, _context: context, mainloop, source })
                            }
                            Err(e) => return self.core.fail(format!("adding the PipeWire source: {e}")),
                        }
                        self.remote = Some(remote);
                        self.dispatch_pw();
                    }
                    Err(e) => self.core.fail(format!("{e:#}")),
                }
            }
            Msg::Failed(e) => self.core.fail(e),
            Msg::Closed => self.core.fail("GNOME closed the remote desktop session".into()),
        }
    }

    fn dispatch_pw(&mut self) {
        if let Some(pw) = &self.pw {
            pw.mainloop.loop_().iterate(pw::loop_::Timeout::None);
        }
        let mut f = self.frames.borrow_mut();
        if std::mem::take(&mut f.fresh) {
            self.core.term.needs_redraw = true;
        }
        if f.received > 0 && !self.pointer_moved_out && self.remote.is_some() {
            drop(f);
            self.init_pointer();
            f = self.frames.borrow_mut();
        }
        if let Some(e) = f.error.take() {
            drop(f);
            self.core.fail(e);
        }
    }

    fn call<B>(&mut self, method: &str, body: &B)
    where
        B: zbus::export::serde::Serialize + zbus::zvariant::DynamicType,
    {
        let Some(r) = &self.remote else { return };
        if let Err(e) = r.session.call_noreply(method, body)
            && !std::mem::replace(&mut self.call_failed, true)
        {
            tracing::warn!("{method} failed: {e}");
        }
    }

    /// GNOME's pointer starts at (0, 0), inside the hot corner's pressure
    /// barriers. The first absolute motion away from there is held by the
    /// barrier and counts as pushing into the corner, so it toggles the
    /// overview. If that first motion is the user reaching for a window,
    /// the overview opens under the pointer and their click lands on it
    /// (closing it) instead of on the window. So once the virtual monitor
    /// exists (the first frame), slide the pointer out along the top edge,
    /// which doesn't push against the barriers, and then to the middle.
    fn init_pointer(&mut self) {
        let (w, h) = match self.frames.borrow().size {
            (0, _) | (_, 0) => self.core.term.size,
            s => s,
        };
        let Some(r) = &self.remote else { return };
        self.pointer_moved_out = true;
        let path = r.stream_path.as_str().to_owned();
        let center = ((w / 2) as f64, (h / 2) as f64);
        self.pointer = Some(center);
        for p in [(center.0, 0.0), center] {
            self.call("NotifyPointerMotionAbsolute", &(path.as_str(), p.0, p.1));
        }
    }

    /// Resize the virtual monitor to the terminal: renegotiate the stream
    /// with the new size, which Mutter applies to the monitor.
    fn apply_virtual_size(&mut self) {
        let size = self.core.term.size;
        let Some(pw) = &self.pw else { return };
        if self.frames.borrow().size == size {
            return;
        }
        tracing::info!("resizing the virtual monitor to {}x{}", size.0, size.1);
        let format = format_pod(size, self.max_fps);
        if let Some(pod) = Pod::from_bytes(&format)
            && let Err(e) = pw.stream.update_params(&mut [pod])
        {
            tracing::warn!("resizing the stream: {e}");
        }
    }

    /// Terminal pixel position to stream coordinates.
    fn to_stream(&self, x: i32, y: i32) -> (f64, f64) {
        let (tw, th) = self.core.term.size;
        let (sw, sh) = match self.frames.borrow().size {
            (0, _) | (_, 0) => (tw, th),
            s => s,
        };
        let sx = x as f64 * sw as f64 / tw.max(1) as f64;
        let sy = y as f64 * sh as f64 / th.max(1) as f64;
        (sx.clamp(0.0, (sw.max(1) - 1) as f64), sy.clamp(0.0, (sh.max(1) - 1) as f64))
    }
}

impl Guest for Gnome {
    fn core(&mut self) -> &mut Core {
        &mut self.core
    }

    fn started(&mut self) {
        self.addr_write = None;
        let Some(fd) = self.addr_read.take() else { return };
        let tx = self.tx.clone();
        std::thread::spawn(move || {
            if let Err(e) = connect(fd, &tx) {
                let _ = tx.send(Msg::Failed(format!("{e:#}")));
            }
        });
    }

    fn render(&mut self) {
        let mut f = self.frames.borrow_mut();
        if f.size.0 == 0 || f.received == 0 {
            self.core.term.needs_redraw = false;
            return;
        }
        self.core.term.begin_frame();
        let damage = std::mem::take(&mut f.damage);
        let size = f.size;
        self.core.term.submit_frame(&f.buf, size.0 as usize, size, damage);
    }

    fn resized(&mut self, _w: u32, _h: u32) {
        if let Some(t) = self.resize_timer.take() {
            self.loop_handle.remove(t);
        }
        let timer = Timer::from_duration(RESIZE_DELAY);
        self.resize_timer = self
            .loop_handle
            .insert_source(timer, |_, _, g: &mut Gnome| {
                g.resize_timer = None;
                g.apply_virtual_size();
                TimeoutAction::Drop
            })
            .ok();
    }

    fn key(&mut self, evdev: u32, pressed: bool) {
        self.call("NotifyKeyboardKeycode", &(evdev, pressed));
    }

    fn mouse(&mut self, action: MouseAction, x: i32, y: i32) {
        let Some(r) = &self.remote else { return };
        let pos = self.to_stream(x, y);
        tracing::trace!(?action, x, y, ?pos, "pointer");
        if self.pointer != Some(pos) || matches!(action, MouseAction::Motion) {
            self.pointer = Some(pos);
            let path = r.stream_path.as_str().to_owned();
            self.call("NotifyPointerMotionAbsolute", &(path, pos.0, pos.1));
        }
        match action {
            MouseAction::Motion => {}
            MouseAction::Press(b) | MouseAction::Release(b) => {
                let button = match b {
                    MouseButton::Left => evdev::BTN_LEFT,
                    MouseButton::Middle => evdev::BTN_MIDDLE,
                    MouseButton::Right => evdev::BTN_RIGHT,
                    MouseButton::Extra(n) => evdev::BTN_SIDE + n as u32,
                };
                self.call("NotifyPointerButton", &(button as i32, matches!(action, MouseAction::Press(_))));
            }
            MouseAction::Scroll(dir) => {
                // Axis 0 is vertical, 1 horizontal; positive is down/right.
                let (axis, steps) = match dir {
                    ScrollDir::Up => (0u32, -1i32),
                    ScrollDir::Down => (0, 1),
                    ScrollDir::Left => (1, -1),
                    ScrollDir::Right => (1, 1),
                };
                self.call("NotifyPointerAxisDiscrete", &(axis, steps));
            }
        }
    }

    fn shutdown(&mut self) {
        let f = self.frames.borrow();
        tracing::info!(received = f.received, with_damage_meta = f.with_damage_meta, "stream frames");
        drop(f);
        if let Some(pw) = self.pw.take() {
            self.loop_handle.remove(pw.source);
            let _ = pw.stream.disconnect();
        }
        if let Some(r) = self.remote.take() {
            let _ = r.session.call_noreply("Stop", &());
        }
    }
}

/// Run GNOME behind the terminal until it exits or the user quits.
pub fn run(term: TermBackend, signals: Signals, mut child: Command, opts: &Options) -> anyhow::Result<i32> {
    pw::init();
    let event_loop: EventLoop<'static, Gnome> = EventLoop::try_new()?;

    let mut fds = [0; 2];
    if unsafe { libc::pipe2(fds.as_mut_ptr(), libc::O_CLOEXEC) } != 0 {
        return Err(std::io::Error::last_os_error()).context("creating a pipe");
    }
    let (addr_read, addr_write) = unsafe { (OwnedFd::from_raw_fd(fds[0]), OwnedFd::from_raw_fd(fds[1])) };
    let w = addr_write.as_raw_fd();
    unsafe {
        child.pre_exec(move || {
            if w == ADDR_FD {
                libc::fcntl(w, libc::F_SETFD, 0);
            } else if libc::dup2(w, ADDR_FD) < 0 {
                return Err(std::io::Error::last_os_error());
            }
            Ok(())
        });
    }
    for var in [
        "WAYLAND_DISPLAY",
        "DBUS_SESSION_BUS_ADDRESS",
        "GNOME_SETUP_DISPLAY",
        "PIPEWIRE_REMOTE",
        "PULSE_SERVER",
        "SWAYSOCK",
        "GNOME_DESKTOP_SESSION_ID",
        "SESSION_MANAGER",
    ] {
        child.env_remove(var);
    }

    let (tx, rx): (Sender<Msg>, Channel<Msg>) = channel::channel();
    event_loop
        .handle()
        .insert_source(rx, |ev, _, g: &mut Gnome| {
            if let channel::Event::Msg(msg) = ev {
                g.on_msg(msg);
            }
        })
        .map_err(|e| anyhow::anyhow!("insert channel source: {e}"))?;

    let mut term = term;
    term.writer.push(b"\x1b[H\x1b[2mwaytty: starting GNOME...\x1b[0m".to_vec());
    let runtime_dir = PathBuf::from(
        child
            .get_envs()
            .find(|(k, _)| *k == "XDG_RUNTIME_DIR")
            .and_then(|(_, v)| v)
            .context("no runtime dir for GNOME")?,
    );
    let mut g = Gnome {
        core: Core::new(term, event_loop.get_signal(), opts.xkb_layout != "us"),
        loop_handle: event_loop.handle(),
        max_fps: opts.max_fps,
        runtime_dir,
        tx,
        addr_read: Some(addr_read),
        addr_write: Some(addr_write),
        remote: None,
        pw: None,
        frames: Rc::new(RefCell::new(Frames::default())),
        resize_timer: None,
        pointer: None,
        pointer_moved_out: false,
        call_failed: false,
    };
    guest::run(event_loop, &mut g, signals, child)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn diff_copy_finds_changed_tiles() {
        let (w, h) = (100u32, 70u32);
        let mut dst = vec![0u32; (w * h) as usize];
        let mut src = dst.clone();
        // Change one pixel in tile (1,0) and one in tile (2,0): one run.
        src[40] = 1;
        src[70] = 2;
        // And one in the last, partial row of tiles.
        src[(69 * w + 99) as usize] = 3;
        let mut out = Vec::new();
        diff_copy(&mut dst, w as usize, &src, w as usize, Rect::new(0, 0, w, h), &mut out);
        assert_eq!(dst, src);
        assert_eq!(out, vec![Rect::new(32, 0, 64, 32), Rect::new(96, 64, 4, 6)]);
        // Nothing changes the second time.
        out.clear();
        diff_copy(&mut dst, w as usize, &src, w as usize, Rect::new(0, 0, w, h), &mut out);
        assert!(out.is_empty());
    }

    #[test]
    fn diff_copy_respects_area_and_stride() {
        let mut dst = vec![0u32; 50 * 50];
        let src_stride = 64;
        let mut src = vec![0u32; src_stride * 50];
        src[10 * src_stride + 10] = 7; // inside the area
        src[45 * src_stride + 45] = 9; // outside it
        let mut out = Vec::new();
        diff_copy(&mut dst, 50, &src, src_stride, Rect::new(5, 5, 20, 20), &mut out);
        assert_eq!(out, vec![Rect::new(5, 5, 20, 20)]);
        assert_eq!(dst[10 * 50 + 10], 7);
        assert_eq!(dst[45 * 50 + 45], 0);
    }

    #[test]
    fn keyfile_layout() {
        let opts = Options {
            xkb_layout: "de".into(),
            xkb_variant: "nodeadkeys".into(),
            xkb_options: Some("caps:escape".into()),
            max_fps: 30,
            isolate: true,
        };
        let k = dconf_keyfile(&opts);
        assert!(k.contains("sources=[('xkb', 'de+nodeadkeys')]"));
        assert!(k.contains("xkb-options=@as ['caps:escape']"));
        let mut opts = Options { xkb_layout: "us'] evil".into(), xkb_variant: String::new(), xkb_options: None, max_fps: 30, isolate: true };
        let k = dconf_keyfile(&opts);
        assert!(k.contains("sources=[('xkb', 'usevil')]"));
        assert!(k.contains("xkb-options=@as []"));
        // Without isolation only the safety keys are set.
        opts.isolate = false;
        let k = dconf_keyfile(&opts);
        assert!(k.contains("disable-lock-screen=true"));
        assert!(!k.contains("input-sources") && !k.contains("enable-animations"));
        assert!(k.contains("lock-enabled=false"));
    }
}

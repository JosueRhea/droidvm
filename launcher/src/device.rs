//! Devices on disk, the droidvm processes that run them, and adb. No UI in here.
//!
//! A device is a folder in `~/.cache/droidvm/instances` holding its disks, plus two small files: `device.conf`, the
//! settings this launcher edits, and `vm.state`, which droidvm keeps locked for as long as the device runs.

use std::collections::HashMap;
use std::fs::{self, File};
use std::io;
use std::os::fd::AsRawFd;
use std::os::unix::process::CommandExt;
use std::path::{Component, Path, PathBuf};
use std::process::{Child, Command, Stdio};

/// The oldest Android that droidvm is known to boot. Google has arm64 images for 21 to 23 too; nobody has tried them.
pub const MIN_API: f32 = 24.0;
/// The versions that droidvm was tried with. Those in between should work too.
const TRIED: [f32; 4] = [24.0, 28.0, 33.0, 37.0];

/// First adb port handed out, above the ones that Google's emulators take. Odd, for the console below it.
const FIRST_PORT: u16 = 5601;

/// Where everything lives on this Mac.
#[derive(Clone, Debug, Default)]
pub struct Paths {
    pub root: PathBuf,
    pub sdk: PathBuf,
    pub droidvm: Option<PathBuf>,
    pub adb: Option<PathBuf>,
}

impl Paths {
    pub fn discover() -> Paths {
        let var = |name: &str| std::env::var_os(name).map(PathBuf::from);
        let home = var("HOME").unwrap_or_default();
        let sdk = [var("ANDROID_HOME"), var("ANDROID_SDK_ROOT"), Some(home.join("Library/Android/sdk"))]
            .into_iter()
            .flatten()
            .find(|p| p.join("system-images").is_dir())
            .unwrap_or_else(|| home.join("Library/Android/sdk"));
        // In the app bundle droidvm sits in Contents/Helpers; in a checkout, in the main crate's target folder.
        let exe = std::env::current_exe().and_then(fs::canonicalize).unwrap_or_default();
        let near = exe.parent().and_then(Path::parent).map(|contents| contents.join("Helpers/droidvm"));
        let checkout = Path::new(env!("CARGO_MANIFEST_DIR")).join("../target/release/droidvm");
        let droidvm = [var("DROIDVM_BIN"), near, Some(checkout)].into_iter().flatten().find(|p| p.is_file());
        let adb = Some(sdk.join("platform-tools/adb")).filter(|p| p.is_file());
        let root = var("DROIDVM_DEVICES").unwrap_or_else(|| home.join(".cache/droidvm/instances"));
        Paths { root, sdk, droidvm, adb }
    }
}

const TV: &str = "Android TV";

/// An Android system image installed by the SDK manager.
#[derive(Clone, Debug, PartialEq)]
pub struct SystemImage {
    /// Relative to the SDK's `system-images`, such as `android-37.2/google_apis_playstore_ps16k/arm64-v8a`.
    pub id: String,
    pub release: String,
    pub api: String,
    pub flavour: &'static str,
}

impl SystemImage {
    pub fn title(&self) -> String {
        format!("Android {}", self.release)
    }

    pub fn detail(&self) -> String {
        format!("API {} · {}", self.api, self.flavour)
    }

    pub fn tried(&self) -> bool {
        self.api.parse::<f32>().is_ok_and(|api| TRIED.contains(&api.floor()))
    }

    /// Whether this image can draw on `screen`. A TV's interface crashes on an upright one.
    pub fn fits(&self, screen: &Screen) -> bool {
        self.flavour != TV || screen.width > screen.height
    }

    /// The usual screens that fit, the one for a new device first.
    pub fn screens(&self) -> Vec<Screen> {
        SCREENS.into_iter().filter(|s| self.fits(s)).collect()
    }

    pub fn supported(&self) -> bool {
        self.api.parse::<f32>().is_ok_and(|api| api >= MIN_API)
    }
}

/// Every arm64 image in the SDK, newest first.
pub fn system_images(sdk: &Path) -> Vec<SystemImage> {
    let base = sdk.join("system-images");
    let list = |dir: &Path| -> Vec<PathBuf> { fs::read_dir(dir).into_iter().flatten().flatten().map(|e| e.path()).collect() };
    let mut images: Vec<SystemImage> = list(&base)
        .iter()
        .flat_map(|api| list(api))
        .map(|tag| tag.join("arm64-v8a"))
        .filter(|dir| dir.join("system.img").is_file() && dir.join("kernel-ranchu").is_file())
        .filter_map(|dir| {
            let id = dir.strip_prefix(&base).ok()?.to_str()?.to_owned();
            let props = pairs(&fs::read_to_string(dir.join("build.prop")).unwrap_or_default());
            let source = pairs(&fs::read_to_string(dir.join("source.properties")).unwrap_or_default());
            let api = source.get("AndroidVersion.ApiLevel").cloned()?;
            let release = props.get("ro.build.version.release").cloned().unwrap_or_else(|| api.clone());
            let flavour = match &id {
                id if id.contains("tv") => TV,
                id if id.contains("playstore") => "Google Play",
                id if id.contains("google") => "Google APIs",
                _ => "AOSP",
            };
            Some(SystemImage { id, release, api, flavour })
        })
        .collect();
    images.sort_by(|a, b| {
        let api = |i: &SystemImage| i.api.parse::<f32>().unwrap_or(0.0);
        api(b).total_cmp(&api(a)).then_with(|| a.id.cmp(&b.id))
    });
    images
}

/// `key=value` lines; anything else is ignored.
pub(crate) fn pairs(text: &str) -> HashMap<String, String> {
    text.lines().filter_map(|l| l.split_once('=')).map(|(k, v)| (k.trim().to_owned(), v.trim().to_owned())).collect()
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Screen {
    pub id: &'static str,
    pub name: &'static str,
    pub width: u32,
    pub height: u32,
    pub density: u32,
}

impl Screen {
    /// A screen of any size, such as one taken over from Android Studio. None if droidvm could not show it.
    pub fn of(width: u32, height: u32, density: u32) -> Option<Screen> {
        let same = |s: &Screen| (s.width, s.height, s.density) == (width, height, density);
        let sizes = 200..=8192;
        (sizes.contains(&width) && sizes.contains(&height) && (80..=960).contains(&density))
            .then(|| SCREENS.into_iter().find(same).unwrap_or(Screen { id: "own", name: "Its own", width, height, density }))
    }

    /// As in `device.conf`: the name of a usual one, or `1344x2992@480`.
    fn read(text: &str) -> Option<Screen> {
        if let Some(usual) = SCREENS.into_iter().find(|s| s.id == text) {
            return Some(usual);
        }
        let (size, density) = text.split_once('@')?;
        let (width, height) = size.split_once('x')?;
        Screen::of(width.parse().ok()?, height.parse().ok()?, density.parse().ok()?)
    }

    fn write(&self) -> String {
        match self.id {
            "own" => format!("{}x{}@{}", self.width, self.height, self.density),
            id => id.to_owned(),
        }
    }
}

pub const SCREENS: [Screen; 6] = [
    Screen { id: "phone", name: "Phone", width: 720, height: 1280, density: 320 },
    Screen { id: "tall", name: "Tall phone", width: 1080, height: 2400, density: 420 },
    Screen { id: "tablet", name: "Tablet", width: 1600, height: 2560, density: 320 },
    Screen { id: "tv", name: "TV", width: 1920, height: 1080, density: 320 },
    Screen { id: "car", name: "Car", width: 1280, height: 720, density: 160 },
    Screen { id: "small-car", name: "Small car", width: 1024, height: 600, density: 160 },
];

#[derive(Clone, Debug, PartialEq)]
pub struct Config {
    pub name: String,
    pub image: String,
    pub ram_mb: u32,
    pub cpus: u32,
    pub screen: Screen,
    /// Draw at the display's own rate rather than 60 frames a second.
    pub full_rate: bool,
    pub headless: bool,
    pub sound: bool,
    pub microphone: bool,
    /// Space for apps and files. Counts when the disk is made; see `Device::disk_gb`.
    pub data_gb: u32,
    pub port: u16,
    /// The device of Android Studio that this one stands in for, by the name tools use.
    pub avd: Option<String>,
}

impl Config {
    pub fn new(name: impl Into<String>, image: impl Into<String>, port: u16) -> Config {
        Config {
            name: name.into(),
            image: image.into(),
            ram_mb: 3072,
            cpus: 6,
            screen: SCREENS[0],
            full_rate: true,
            headless: false,
            sound: true,
            microphone: false,
            data_gb: 10,
            port,
            avd: None,
        }
    }

    /// Reads settings over `self`, so a missing or mangled line keeps its default.
    fn read(mut self, text: &str) -> Config {
        let p = pairs(text);
        let get = |k: &str| p.get(k).filter(|v| !v.is_empty());
        let num = |k: &str, range: std::ops::RangeInclusive<u32>| get(k).and_then(|v| v.parse().ok()).filter(|n| range.contains(n));
        if let Some(v) = get("name") {
            self.name = v.clone();
        }
        if let Some(v) = get("image") {
            self.image = v.clone();
        }
        self.ram_mb = num("ram_mb", 1024..=65536).unwrap_or(self.ram_mb);
        self.cpus = num("cpus", 1..=64).unwrap_or(self.cpus);
        self.port = num("port", 1024..=65535).map_or(self.port, |n| n as u16);
        self.screen = get("screen").and_then(|v| Screen::read(v)).unwrap_or(self.screen);
        self.avd = get("avd").cloned().or(self.avd);
        self.full_rate = get("full_rate").map_or(self.full_rate, |v| v == "1");
        self.headless = get("headless").map_or(self.headless, |v| v == "1");
        self.sound = get("sound").map_or(self.sound, |v| v == "1");
        self.microphone = get("microphone").map_or(self.microphone, |v| v == "1");
        self.data_gb = num("data_gb", 2..=2048).unwrap_or(self.data_gb);
        self
    }

    fn write(&self) -> String {
        let on = |b: bool| b as u8;
        let avd = self.avd.as_ref().map_or(String::new(), |a| format!("avd={a}\n"));
        format!(
            "name={}\nimage={}\nram_mb={}\ncpus={}\nscreen={}\nfull_rate={}\nheadless={}\nsound={}\nmicrophone={}\ndata_gb={}\nport={}\n{avd}",
            self.name,
            self.image,
            self.ram_mb,
            self.cpus,
            self.screen.write(),
            on(self.full_rate),
            on(self.headless),
            on(self.sound),
            on(self.microphone),
            self.data_gb,
            self.port
        )
    }
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Status {
    Off,
    Starting,
    /// Seconds from start to a finished boot.
    On(f32),
    Stopping,
}

#[derive(Clone, Debug, PartialEq)]
pub struct Device {
    pub id: String,
    pub config: Config,
    pub status: Status,
    /// The adb port of the running process, which may differ from `config.port` if it was started from a terminal.
    pub live_port: u16,
    /// The size of the disk for apps and files, once there is one. It cannot change without losing what is on it.
    pub disk_gb: Option<u32>,
}

impl Device {
    pub fn serial(&self) -> String {
        serial(if self.status == Status::Off { self.config.port } else { self.live_port })
    }

    /// The name that adb and tools use. They allow only these characters.
    pub fn avd_name(&self) -> String {
        avd_name(&self.config)
    }
}

fn avd_name(config: &Config) -> String {
    let plain = |c: char| if c.is_ascii_alphanumeric() || "._-".contains(c) { c } else { '_' };
    config.avd.clone().unwrap_or_else(|| config.name.chars().map(plain).collect())
}

/// What adb calls the device on this port. As in droidvm's src/services/adb.rs.
pub fn serial(port: u16) -> String {
    match port {
        5555..=5683 if port % 2 == 1 => format!("emulator-{}", port - 1),
        _ => format!("127.0.0.1:{port}"),
    }
}

/// Reads all devices, by name. Folders without a `device.conf` came from the command line and get defaults.
pub fn devices(paths: &Paths, images: &[SystemImage]) -> Vec<Device> {
    let newest = images.iter().find(|i| i.supported()).map_or("", |i| i.id.as_str());
    let mut dirs: Vec<(String, PathBuf)> = fs::read_dir(&paths.root)
        .into_iter()
        .flatten()
        .flatten()
        .filter(|e| e.path().join("userdata.img").is_file() || e.path().join("device.conf").is_file())
        .filter_map(|e| Some((e.file_name().into_string().ok()?, e.path())))
        .collect();
    dirs.sort();
    let mut out: Vec<Device> = Vec::new();
    for (id, dir) in dirs {
        let text = fs::read_to_string(dir.join("device.conf")).unwrap_or_default();
        let taken: Vec<u16> = out.iter().map(|d| d.config.port).collect();
        let disk_gb = fs::metadata(dir.join("userdata.img")).ok().map(|m| (m.len() >> 30) as u32);
        let mut config = Config::new(name_from_id(&id), newest, free_port(&taken));
        config.data_gb = disk_gb.filter(|gb| *gb >= 2).unwrap_or(config.data_gb);
        let config = config.read(&text);
        let (status, port) = status(&dir);
        out.push(Device { id, live_port: port.unwrap_or(config.port), config, status, disk_gb });
    }
    out.sort_by_cached_key(|d| d.config.name.to_lowercase());
    out
}

pub fn free_port(taken: &[u16]) -> u16 {
    (FIRST_PORT..).step_by(2).find(|p| !taken.contains(p)).unwrap_or(FIRST_PORT)
}

/// `port`, or the next one no program is using. The console needs the one below it.
pub fn open_port(port: u16) -> u16 {
    let unused = |p: u16| std::net::TcpListener::bind(("127.0.0.1", p)).is_ok();
    (port..=u16::MAX).step_by(2).find(|p| unused(*p) && unused(p - 1)).unwrap_or(port)
}

/// `pixel-api37` to `Pixel API 37`.
fn name_from_id(id: &str) -> String {
    let word = |w: &str| match w.strip_prefix("api") {
        Some(n) if !n.is_empty() && n.bytes().all(|b| b.is_ascii_digit()) => format!("API {n}"),
        _ => w.chars().take(1).flat_map(char::to_uppercase).chain(w.chars().skip(1)).collect(),
    };
    id.split(['-', '_']).filter(|w| !w.is_empty()).map(word).collect::<Vec<_>>().join(" ")
}

/// What droidvm says about the folder. The lock is the truth: the kernel drops it however the process ends.
fn status(dir: &Path) -> (Status, Option<u16>) {
    let Ok(file) = File::open(dir.join("vm.state")) else { return (Status::Off, None) };
    if unsafe { libc::flock(file.as_raw_fd(), libc::LOCK_SH | libc::LOCK_NB) } == 0 {
        return (Status::Off, None);
    }
    let state = pairs(&fs::read_to_string(dir.join("vm.state")).unwrap_or_default());
    let port = state.get("port").and_then(|p| p.parse().ok());
    let status = match state.get("boot").and_then(|b| b.parse().ok()) {
        _ if state.contains_key("stopping") => Status::Stopping,
        Some(secs) => Status::On(secs),
        None => Status::Starting,
    };
    (status, port)
}

pub fn status_now(paths: &Paths, id: &str) -> Status {
    status(&paths.root.join(id)).0
}

pub fn save(paths: &Paths, id: &str, config: &Config) -> io::Result<()> {
    let dir = paths.root.join(id);
    let tmp = dir.join("device.conf.new");
    fs::write(&tmp, config.write())?;
    fs::rename(tmp, dir.join("device.conf"))
}

/// Creates the folder and settings; droidvm makes the disks on first start. Returns the new device's id.
pub fn create(paths: &Paths, config: &Config) -> io::Result<String> {
    let slug: String = config.name.to_lowercase().chars().map(|c| if c.is_ascii_alphanumeric() { c } else { '-' }).collect();
    let slug = slug.split('-').filter(|w| !w.is_empty()).collect::<Vec<_>>().join("-");
    let slug = if slug.is_empty() { "device".to_owned() } else { slug };
    fs::create_dir_all(&paths.root)?;
    for n in 1.. {
        let id = if n == 1 { slug.clone() } else { format!("{slug}-{n}") };
        match fs::create_dir(paths.root.join(&id)) {
            Ok(()) => return save(paths, &id, config).map(|()| id),
            Err(e) if e.kind() == io::ErrorKind::AlreadyExists => {}
            Err(e) => return Err(e),
        }
    }
    unreachable!()
}

/// The folder to throw away when deleting a device. An error while it runs, or if `id` is not a plain folder name.
pub fn deletable(paths: &Paths, id: &str) -> Result<PathBuf, String> {
    let mut parts = Path::new(id).components();
    let plain = matches!((parts.next(), parts.next()), (Some(Component::Normal(name)), None) if name == id);
    let dir = paths.root.join(id);
    if !plain || !dir.is_dir() || dir.is_symlink() {
        return Err("Not a device folder".into());
    }
    match status(&dir).0 {
        Status::Off => Ok(dir),
        _ => Err("Stop the device first".into()),
    }
}

/// What to throw away to make a device as good as new: its disks and its picture. Its settings stay.
pub fn erasable(paths: &Paths, id: &str) -> Result<Vec<PathBuf>, String> {
    let dir = deletable(paths, id)?;
    let disks = ["userdata.img", "cache.img", "encryptionkey.img", "screen.png"].map(|name| dir.join(name));
    Ok(disks.into_iter().filter(|p| p.is_file()).collect())
}

pub fn log_path(paths: &Paths, id: &str) -> PathBuf {
    paths.root.join(id).join("droidvm.log")
}

fn arguments(paths: &Paths, id: &str, c: &Config) -> Vec<String> {
    let image = paths.sdk.join("system-images").join(&c.image);
    let mut args: Vec<String> = [
        ("--name", c.name.clone()),
        ("--avd-name", avd_name(c)),
        ("--sdk-image", image.display().to_string()),
        ("--data-dir", paths.root.join(id).display().to_string()),
        ("--ram-mb", c.ram_mb.to_string()),
        ("--cpus", c.cpus.to_string()),
        ("--width", c.screen.width.to_string()),
        ("--height", c.screen.height.to_string()),
        ("--density", c.screen.density.to_string()),
        ("--fps", if c.full_rate { 0 } else { 60 }.to_string()),
        ("--data-gb", c.data_gb.to_string()),
        ("--adb-port", c.port.to_string()),
    ]
    .into_iter()
    .flat_map(|(k, v)| [k.to_owned(), v])
    .collect();
    for (flag, wanted) in [("--headless", c.headless), ("--mute", !c.sound), ("--microphone", c.microphone)] {
        if wanted {
            args.push(flag.into());
        }
    }
    args
}

/// droidvm with everything it needs to run the device.
pub fn command(paths: &Paths, id: &str, config: &Config) -> Result<Command, String> {
    let bin = paths.droidvm.as_ref().ok_or("droidvm is missing. Build it with scripts/launcher.sh")?;
    let mut cmd = Command::new(bin);
    cmd.args(arguments(paths, id, config)).stdin(Stdio::null());
    Ok(cmd)
}

/// Starts the device in its own session, so it outlives the launcher.
pub fn start(paths: &Paths, id: &str, config: &Config) -> Result<Child, String> {
    let log = File::create(log_path(paths, id)).map_err(|e| format!("Cannot write the log: {e}"))?;
    let err = log.try_clone().map_err(|e| e.to_string())?;
    // The device reports the port it really uses in vm.state, so a detour needs no saving.
    let config = Config { port: open_port(config.port), ..config.clone() };
    let mut cmd = command(paths, id, &config)?;
    cmd.stdout(log).stderr(err);
    // SAFETY: setsid is async-signal-safe and touches no memory.
    unsafe {
        cmd.pre_exec(|| {
            libc::setsid();
            Ok(())
        });
    }
    cmd.spawn().map_err(|e| format!("Cannot start droidvm: {e}"))
}

/// Whether the last run got as far as a booted Android, or was asked to stop before that.
pub fn ended_well(paths: &Paths, id: &str) -> bool {
    let state = fs::read_to_string(paths.root.join(id).join("vm.state")).unwrap_or_default();
    state.contains("boot=") || state.contains("stopping=")
}

/// The line of a failed run's log that says why.
pub fn failure_reason(paths: &Paths, id: &str) -> String {
    let log = fs::read(log_path(paths, id)).unwrap_or_default();
    let log = String::from_utf8_lossy(&log);
    let said = log.lines().rev().find_map(|l| l.split_once("Fatal VM error: ").or_else(|| l.split_once("Error: ")).map(|(_, m)| m));
    said.unwrap_or("Android stopped before it finished starting. The log has the details").trim().trim_matches('"').to_owned()
}

/// Asks droidvm to shut Android down. A second call cuts the power.
pub fn stop(paths: &Paths, id: &str) {
    let dir = paths.root.join(id);
    if status(&dir).0 == Status::Off {
        return;
    }
    let state = pairs(&fs::read_to_string(dir.join("vm.state")).unwrap_or_default());
    if let Some(pid) = state.get("pid").and_then(|p| p.parse::<i32>().ok()).filter(|&p| p > 1) {
        // SAFETY: plain syscall. The lock on vm.state was held just now, so the pid is still droidvm's.
        unsafe { libc::kill(pid, libc::SIGTERM) };
    }
}

fn adb(paths: &Paths, serial: &str, args: &[&str]) -> Result<Vec<u8>, String> {
    let bin = paths.adb.as_ref().ok_or("adb is missing. Install the SDK's platform-tools")?;
    let out = Command::new(bin).args(["-s", serial]).args(args).stdin(Stdio::null()).output().map_err(|e| e.to_string())?;
    if out.status.success() {
        return Ok(out.stdout);
    }
    let text = [out.stderr, out.stdout].concat();
    let text = String::from_utf8_lossy(&text);
    // adb ends with the useful part: "adb: failed to install x.apk: Failure [INSTALL_FAILED_OLDER_SDK: ...]"
    Err(text.lines().rev().find(|l| !l.trim().is_empty()).unwrap_or("adb failed").trim().to_owned())
}

pub fn install(paths: &Paths, serial: &str, apk: &Path) -> Result<(), String> {
    adb(paths, serial, &["install", "-r", &apk.display().to_string()]).map(drop)
}

/// Saves what the device shows now as its picture in the launcher.
pub fn capture(paths: &Paths, id: &str, serial: &str) -> Option<Vec<u8>> {
    let png = adb(paths, serial, &["exec-out", "screencap", "-p"]).ok().filter(|b| b.starts_with(b"\x89PNG"))?;
    fs::write(paths.root.join(id).join("screen.png"), &png).ok()?;
    Some(png)
}

pub fn picture(paths: &Paths, id: &str) -> Option<Vec<u8>> {
    fs::read(paths.root.join(id).join("screen.png")).ok()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn scratch(name: &str) -> Paths {
        let base = std::env::temp_dir().join(format!("droidvm-launcher-{name}-{}", std::process::id()));
        let _ = fs::remove_dir_all(&base);
        fs::create_dir_all(&base).unwrap();
        Paths { root: base.join("devices"), sdk: base.join("sdk"), droidvm: None, adb: None }
    }

    #[test]
    fn config_survives_a_round_trip() {
        let mut c = Config::new("My = phone", "android-37.2/x/arm64-v8a", 5603);
        c.screen = SCREENS[2];
        c.full_rate = false;
        c.headless = true;
        c.sound = false;
        c.microphone = true;
        c.data_gb = 64;
        assert_eq!(Config::new("other", "", 1).read(&c.write()), c);
        c.screen = Screen::of(1344, 2992, 480).unwrap();
        c.avd = Some("Pixel_9".into());
        assert_eq!(Config::new("other", "", 1).read(&c.write()), c);
        assert_eq!(Screen::of(1280, 720, 160).unwrap().id, "car");
        assert_eq!((Screen::read("0x0@1"), Screen::read("99999x100@160")), (None, None));
    }

    #[test]
    fn mangled_settings_keep_their_defaults() {
        let c = Config::new("a", "img", 5601).read("ram_mb=lots\ncpus=0\nscreen=watch\nport=99999\nname=\n\nnonsense");
        assert_eq!(c, Config::new("a", "img", 5601));
    }

    #[test]
    fn settings_become_arguments() {
        let mut c = Config::new("a", "img", 5601);
        let flags = |c: &Config| {
            let args = arguments(&Paths::default(), "a", c);
            ["--headless", "--mute", "--microphone"].map(|f| args.iter().any(|a| a == f))
        };
        assert_eq!(flags(&c), [false; 3]);
        (c.headless, c.sound, c.microphone, c.data_gb) = (true, false, true, 32);
        assert_eq!(flags(&c), [true; 3]);
        assert!(arguments(&Paths::default(), "a", &c).windows(2).any(|w| w == ["--data-gb", "32"]));
    }

    #[test]
    fn erasing_takes_the_disks_and_leaves_the_settings() {
        let paths = scratch("erase");
        let id = create(&paths, &Config::new("a", "", 5601)).unwrap();
        assert_eq!(devices(&paths, &[])[0].disk_gb, None);
        assert_eq!(erasable(&paths, &id), Ok(vec![]));
        let disk = paths.root.join(&id).join("userdata.img");
        File::create(&disk).unwrap().set_len(2 << 30).unwrap();
        assert_eq!(devices(&paths, &[])[0].disk_gb, Some(2));
        assert_eq!(erasable(&paths, &id), Ok(vec![disk]));
        assert!(erasable(&paths, "..").is_err());
        fs::remove_dir_all(paths.root.parent().unwrap()).unwrap();
    }

    #[test]
    fn images_say_what_runs() {
        let image = |api: &str, flavour| SystemImage { id: String::new(), release: String::new(), api: api.into(), flavour };
        let runs = |api: &str| (image(api, "AOSP").supported(), image(api, "AOSP").tried());
        assert_eq!([runs("37.2"), runs("30"), runs("24"), runs("23"), runs("Baklava")], [(true, true), (true, false), (true, true), (false, false), (false, false)]);
        assert_eq!(image("33", TV).screens().iter().map(|s| s.id).collect::<Vec<_>>(), ["tv", "car", "small-car"]);
        assert_eq!(image("28", "AOSP").screens(), SCREENS);
    }

    #[test]
    fn a_port_in_use_is_skipped() {
        let busy = std::net::TcpListener::bind(("127.0.0.1", 0)).unwrap();
        let port = busy.local_addr().unwrap().port();
        assert_ne!(open_port(port), port);
        drop(busy);
        assert_eq!(open_port(port), port);
    }

    #[test]
    fn folders_from_the_command_line_get_a_name_and_a_free_port() {
        let paths = scratch("adopt");
        for id in ["pixel-api37", "work"] {
            fs::create_dir_all(paths.root.join(id)).unwrap();
            fs::write(paths.root.join(id).join("userdata.img"), "").unwrap();
        }
        fs::create_dir_all(paths.root.join("unrelated")).unwrap();
        let found = devices(&paths, &[]);
        let summary: Vec<_> = found.iter().map(|d| (d.config.name.as_str(), d.config.port, d.status)).collect();
        assert_eq!(summary, [("Pixel API 37", 5601, Status::Off), ("Work", 5603, Status::Off)]);
        fs::remove_dir_all(paths.root.parent().unwrap()).unwrap();
    }

    #[test]
    fn devices_with_the_same_name_get_their_own_folders() {
        let paths = scratch("create");
        let config = Config::new("Test: phone!", "", 5601);
        assert_eq!(create(&paths, &config).unwrap(), "test-phone");
        assert_eq!(create(&paths, &config).unwrap(), "test-phone-2");
        assert_eq!(create(&paths, &Config::new("日本", "", 5601)).unwrap(), "device");
        assert_eq!(devices(&paths, &[]).len(), 3);
        fs::remove_dir_all(paths.root.parent().unwrap()).unwrap();
    }

    #[test]
    fn status_follows_the_lock_and_a_running_device_cannot_be_deleted() {
        let paths = scratch("status");
        let id = create(&paths, &Config::new("a", "", 5601)).unwrap();
        let dir = paths.root.join(&id);
        // Left behind by a process that crashed: says it booted, but nobody holds the lock.
        fs::write(dir.join("vm.state"), "pid=1\nport=5601\nboot=2.81\n").unwrap();
        assert_eq!(status(&dir), (Status::Off, None));
        let vm = File::open(dir.join("vm.state")).unwrap();
        assert_eq!(unsafe { libc::flock(vm.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) }, 0);
        assert_eq!(status(&dir), (Status::On(2.81), Some(5601)));
        assert!(deletable(&paths, &id).is_err());
        fs::write(dir.join("vm.state"), "pid=1\nport=5601\nstopping=1\n").unwrap();
        assert_eq!(status(&dir).0, Status::Stopping);
        drop(vm);
        assert_eq!(deletable(&paths, &id), Ok(dir));
        fs::remove_dir_all(paths.root.parent().unwrap()).unwrap();
    }

    #[test]
    fn deleting_stays_inside_the_devices_folder() {
        let paths = scratch("escape");
        fs::create_dir_all(&paths.root).unwrap();
        fs::create_dir_all(&paths.sdk).unwrap();
        for id in ["", "..", "../sdk", ".", "gone", "./"] {
            assert!(deletable(&paths, id).is_err(), "{id:?}");
        }
        fs::remove_dir_all(paths.root.parent().unwrap()).unwrap();
    }

    #[test]
    fn failure_reason_prefers_the_error_line() {
        let paths = scratch("reason");
        let id = create(&paths, &Config::new("a", "", 5601)).unwrap();
        fs::write(log_path(&paths, &id), "[droidvm] Creating\n[droidvm] Fatal VM error: No space left\n[gfx] bye\n").unwrap();
        assert_eq!(failure_reason(&paths, &id), "No space left");
        fs::write(log_path(&paths, &id), "Error: \"already running\"\n").unwrap();
        assert_eq!(failure_reason(&paths, &id), "already running");
        fs::remove_dir_all(paths.root.parent().unwrap()).unwrap();
    }
}

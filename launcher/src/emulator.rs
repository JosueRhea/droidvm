//! A stand-in for the Android SDK's `emulator` command, so that tools which start virtual devices get droidvm.
//!
//! It knows the devices made in Android Studio and the launcher's own. One made in Android Studio gets a folder of its
//! own among the launcher's devices the first time it starts, with the same name, image and screen, and an empty disk.
//! Whatever droidvm cannot do goes to Google's emulator, unchanged.

use std::collections::HashMap;
use std::fs::{self, File};
use std::os::fd::AsRawFd;
use std::os::unix::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::{Duration, Instant};

use crate::device::{self, Config, Device, Paths, Screen, Status, SystemImage};

/// Options of Google's emulator that change nothing here: droidvm works that way anyway, or has no use for them.
const IGNORED: &[&str] = &[
    "-no-boot-anim", "-no-metrics", "-metrics-collection", "-no-snapshot", "-no-snapshot-load", "-no-snapshot-save", "-no-snapstorage",
    "-no-cache", "-no-passive-gps", "-netfast", "-no-skin", "-no-hidpi-scaling", "-no-location-ui", "-delay-adb", "-skip-adb-auth",
    "-verbose", "-fixed-scale",
];
/// The same, each followed by a value.
const IGNORED_WITH_VALUE: &[&str] = &["-gpu", "-accel", "-skin", "-skindir", "-camera-back", "-camera-front", "-netdelay", "-netspeed"];

#[derive(Debug, Default, PartialEq)]
struct Request {
    name: String,
    console: Option<u16>,
    hidden: bool,
    mute: bool,
    wipe: bool,
    ram_mb: Option<u32>,
    cpus: Option<u32>,
}

/// What was asked for, or why only Google's emulator can do it.
fn parse(args: &[String]) -> Result<Request, String> {
    let mut r = Request::default();
    let mut args = args.iter().map(String::as_str);
    while let Some(arg) = args.next() {
        // As Google's, both -port and --port.
        let flag = if arg.starts_with("--") { &arg[1..] } else { arg };
        let mut value = || args.next().ok_or(format!("{flag} needs a value"));
        let number = |v: &str| v.parse::<u32>().map_err(|_| format!("{flag} {v} is not a number"));
        match flag {
            _ if flag.starts_with('@') => r.name = flag[1..].to_owned(),
            "-avd" => r.name = value()?.trim_start_matches('@').to_owned(),
            "-port" => {
                let port = number(value()?)?;
                if !(5554..=5682).contains(&port) || port % 2 != 0 {
                    return Err(format!("-port {port} is not an even number from 5554 to 5682"));
                }
                r.console = Some(port as u16);
            }
            "-no-window" => r.hidden = true,
            "-no-audio" | "-noaudio" => r.mute = true,
            "-wipe-data" => r.wipe = true,
            "-memory" => r.ram_mb = Some(number(value()?)?.max(1024)),
            "-cores" => r.cpus = Some(number(value()?)?.max(1)),
            _ if IGNORED.contains(&flag) => {}
            _ if IGNORED_WITH_VALUE.contains(&flag) => drop(value()?),
            _ => return Err(format!("droidvm has no {arg}")),
        }
    }
    if r.name.is_empty() { Err("no device was named".into()) } else { Ok(r) }
}

/// A virtual device made in Android Studio or with `avdmanager`.
#[derive(Debug, PartialEq)]
struct Avd {
    name: String,
    config: HashMap<String, String>,
}

/// Where they are: the first of these folders that exists, as Google's tools look for them.
fn avd_home() -> Option<PathBuf> {
    let var = |name: &str| std::env::var_os(name).filter(|v| !v.is_empty()).map(PathBuf::from);
    [
        var("ANDROID_AVD_HOME"),
        var("ANDROID_USER_HOME").map(|p| p.join("avd")),
        var("ANDROID_EMULATOR_HOME").map(|p| p.join("avd")),
        var("HOME").map(|p| p.join(".android/avd")),
    ]
    .into_iter()
    .flatten()
    .find(|p| p.is_dir())
}

fn avds(home: &Path) -> Vec<Avd> {
    let mut found: Vec<Avd> = fs::read_dir(home)
        .into_iter()
        .flatten()
        .flatten()
        .filter_map(|e| {
            let file = e.path();
            let name = file.file_name()?.to_str()?.strip_suffix(".ini")?.to_owned();
            let ini = device::pairs(&fs::read_to_string(&file).ok()?);
            let dir = ini.get("path").map(PathBuf::from).filter(|p| p.is_dir()).unwrap_or_else(|| home.join(format!("{name}.avd")));
            let config = device::pairs(&fs::read_to_string(dir.join("config.ini")).ok()?);
            Some(Avd { name, config })
        })
        .collect();
    found.sort_by(|a, b| a.name.cmp(&b.name));
    found
}

/// The settings of a droidvm device like `avd`, or why droidvm cannot run it.
fn adopt(avd: &Avd, images: &[SystemImage], port: u16) -> Result<Config, String> {
    let get = |k: &str| avd.config.get(k).map(String::as_str).unwrap_or_default();
    let dir = get("image.sysdir.1").trim_matches('/');
    let id = dir.split_once("system-images/").map_or(dir, |(_, id)| id);
    let image = images.iter().find(|i| i.id == id).ok_or(format!("its system image {id:?} is not an arm64 one in this SDK"))?;
    if !image.tried() {
        return Err(format!("droidvm was not tried with {} yet", image.title()));
    }
    let mut c = Config::new(avd.name.replace('_', " "), id, port);
    c.avd = Some(avd.name.clone());
    c.screen = image.screens()[0];
    let number = |k: &str| get(k).parse::<u32>().ok().filter(|n| *n > 0);
    if let (Some(width), Some(height)) = (number("hw.lcd.width"), number("hw.lcd.height")) {
        let density = number("hw.lcd.density").unwrap_or(width.min(height) * 160 / 360);
        c.screen = Screen::of(width, height, density).ok_or(format!("its screen of {width} x {height} is out of range"))?;
        if !image.fits(&c.screen) {
            return Err("droidvm can only show Android TV on a wide screen".into());
        }
    }
    Ok(c)
}

/// The names to offer: those made in Android Studio, then the launcher's own.
fn names(avds: &[Avd], devices: &[Device]) -> Vec<String> {
    let mut names: Vec<String> = avds.iter().map(|a| a.name.clone()).collect();
    for name in devices.iter().map(Device::avd_name) {
        if !names.contains(&name) {
            names.push(name);
        }
    }
    names
}

/// The SDK that `sdk` is, or was made from: scripts/sdk.sh makes one that consists of links.
fn real_sdk(sdk: &Path) -> PathBuf {
    let tools = fs::canonicalize(sdk.join("platform-tools")).ok();
    tools.as_deref().and_then(Path::parent).unwrap_or(sdk).to_owned()
}

/// Becomes Google's emulator. Returns only if that fails.
fn google(paths: &Paths, args: &[String]) -> i32 {
    let sdk = real_sdk(&paths.sdk);
    let bin = sdk.join("emulator/emulator");
    let ours = |p: &Path| fs::canonicalize(p).ok() == std::env::current_exe().ok().and_then(|e| fs::canonicalize(e).ok());
    if !bin.is_file() || ours(&bin) {
        eprintln!("ERROR   | Google's emulator is not installed in {}", sdk.display());
        return 1;
    }
    let e = Command::new(&bin).args(args).env("ANDROID_HOME", &sdk).env("ANDROID_SDK_ROOT", &sdk).exec();
    eprintln!("ERROR   | Cannot start {}: {e}", bin.display());
    1
}

/// Becomes droidvm. Returns only if that fails.
fn run(paths: &Paths, images: &[SystemImage], devices: &[Device], r: &Request, device: &Device) -> Result<(), String> {
    // adb forgets a device some seconds before it is off, and tools take that as the moment to start it again, or to
    // give its port to another.
    let in_the_way = |d: &&Device| d.id == device.id || (r.console.is_some() && r.console.map(|p| p + 1) == Some(d.live_port));
    let until = Instant::now() + Duration::from_secs(30);
    for other in devices.iter().filter(in_the_way) {
        while device::status_now(paths, &other.id) == Status::Stopping && Instant::now() < until {
            std::thread::sleep(Duration::from_millis(50));
        }
    }
    let status = device::status_now(paths, &device.id);
    if status != Status::Off {
        return Err(format!("{} is already running as {}", device.avd_name(), device.serial()));
    }
    if r.wipe {
        for file in device::erasable(paths, &device.id)? {
            fs::remove_file(&file).map_err(|e| format!("Cannot erase {}: {e}", file.display()))?;
        }
    }
    let mut c = device.config.clone();
    if !images.iter().any(|i| i.id == c.image) {
        return Err(format!("The system image of {} is not installed: {}", device.avd_name(), c.image));
    }
    c.headless |= r.hidden;
    c.sound &= !r.mute;
    c.ram_mb = r.ram_mb.unwrap_or(c.ram_mb);
    c.cpus = r.cpus.unwrap_or(c.cpus);
    // Another emulator may have a port that was asked for. droidvm says so then, as the caller waits for that very one.
    c.port = r.console.map_or_else(|| device::open_port(5555), |p| p + 1);
    let mut command = device::command(paths, &device.id, &c)?;
    let path = device::log_path(paths, &device.id);
    let log = File::create(&path).map_err(|e| format!("Cannot write the log: {e}"))?;
    println!("INFO    | Starting {} in droidvm as {}. Log: {}", device.avd_name(), device::serial(c.port), path.display());
    // The log is where the launcher looks for the reason when something fails.
    // SAFETY: plain calls on descriptors that are open.
    unsafe {
        libc::dup2(log.as_raw_fd(), 1);
        libc::dup2(log.as_raw_fd(), 2);
    }
    // In place of this process, so that whoever started it can also watch and stop it.
    Err(format!("Cannot start droidvm: {}", command.exec()))
}

pub fn main() -> i32 {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let paths = Paths::discover();
    if std::env::var("DROIDVM_EMULATOR").is_ok_and(|v| v == "google") {
        return google(&paths, &args);
    }
    let avds = avd_home().map(|h| avds(&h)).unwrap_or_default();
    let images = device::system_images(&paths.sdk);
    let devices = device::devices(&paths, &images);
    if let [only] = &args[..] && only.trim_start_matches('-') == "list-avds" {
        names(&avds, &devices).iter().for_each(|n| println!("{n}"));
        return 0;
    }
    let starts = args.iter().any(|a| a.starts_with('@') || a == "-avd" || a == "--avd");
    if !starts {
        // Questions about versions, acceleration, webcams and so on.
        return google(&paths, &args);
    }
    let request = match parse(&args) {
        Ok(r) => r,
        Err(why) => {
            eprintln!("INFO    | Using Google's emulator: {why}");
            return google(&paths, &args);
        }
    };
    let known = devices.iter().find(|d| d.avd_name() == request.name).cloned();
    let device = match (known, avds.iter().find(|a| a.name == request.name)) {
        (Some(device), _) => device,
        (None, Some(avd)) => {
            let taken: Vec<u16> = device::devices(&paths, &images).iter().map(|d| d.config.port).collect();
            let config = match adopt(avd, &images, device::free_port(&taken)) {
                Ok(config) => config,
                Err(why) => {
                    eprintln!("INFO    | Using Google's emulator for {}: {why}", avd.name);
                    return google(&paths, &args);
                }
            };
            match device::create(&paths, &config) {
                Ok(id) => Device { id, live_port: config.port, config, status: Status::Off, disk_gb: None },
                Err(e) => {
                    eprintln!("ERROR   | Cannot create the device: {e}");
                    return 1;
                }
            }
        }
        (None, None) => {
            eprintln!("ERROR   | Unknown AVD name [{}], use -list-avds to see valid list.", request.name);
            return 1;
        }
    };
    match run(&paths, &images, &devices, &request, &device) {
        Ok(()) => 0,
        Err(why) => {
            eprintln!("ERROR   | {why}");
            1
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn args(line: &str) -> Vec<String> {
        line.split_whitespace().map(str::to_owned).collect()
    }

    #[test]
    fn understands_how_tools_start_devices() {
        // T3 Code's device hub, agent-device, serve-emu, and Expo.
        let hub = parse(&args("-avd Pixel_9 -no-audio -no-window -no-metrics -gpu auto -no-boot-anim -port 5556")).unwrap();
        assert_eq!(hub, Request { name: "Pixel_9".into(), console: Some(5556), hidden: true, mute: true, ..Default::default() });
        assert_eq!(parse(&args("-avd a -no-window -no-audio")).unwrap().name, "a");
        assert_eq!(parse(&args("@a -port 5554 -no-metrics")).unwrap().console, Some(5554));
        let expo = parse(&args("@a")).unwrap();
        assert_eq!((expo.hidden, expo.mute, expo.console), (false, false, None));
        assert_eq!(parse(&args("-avd a -memory 4096 --cores 4 -wipe-data")).unwrap(), Request { name: "a".into(), ram_mb: Some(4096), cpus: Some(4), wipe: true, ..Default::default() });
    }

    #[test]
    fn leaves_the_rest_to_google() {
        for line in ["-avd a -http-proxy x:1", "-avd a -port 5555", "-avd a -port", "-avd a -qemu -m 1", "-no-window", "-avd a -snapshot b"] {
            assert!(parse(&args(line)).is_err(), "{line}");
        }
    }

    fn avd(name: &str, config: &str) -> Avd {
        Avd { name: name.into(), config: device::pairs(config) }
    }

    fn image(id: &str, api: &str, flavour: &'static str) -> SystemImage {
        SystemImage { id: id.into(), release: api.into(), api: api.into(), flavour }
    }

    #[test]
    fn a_device_from_android_studio_keeps_its_name_image_and_screen() {
        let images = [image("android-37.2/x/arm64-v8a", "37.2", "Google Play"), image("android-30/x/arm64-v8a", "30", "AOSP")];
        let pixel = avd("Pixel_9_Pro_XL", "image.sysdir.1=system-images/android-37.2/x/arm64-v8a/\nhw.lcd.width=1344\nhw.lcd.height=2992\nhw.lcd.density=480");
        let c = adopt(&pixel, &images, 5601).unwrap();
        assert_eq!((c.name.as_str(), c.avd.as_deref(), c.image.as_str()), ("Pixel 9 Pro XL", Some("Pixel_9_Pro_XL"), "android-37.2/x/arm64-v8a"));
        assert_eq!((c.screen.width, c.screen.height, c.screen.density), (1344, 2992, 480));
        assert!(adopt(&avd("a", "image.sysdir.1=system-images/android-30/x/arm64-v8a/"), &images, 5601).unwrap_err().contains("not tried"));
        assert!(adopt(&avd("a", "image.sysdir.1=system-images/android-37.2/x/x86_64/"), &images, 5601).is_err());
    }

    #[test]
    fn a_device_is_listed_once() {
        let made = |name: &str, avd: Option<&str>| {
            let mut config = Config::new(name, "", 5601);
            config.avd = avd.map(str::to_owned);
            Device { id: name.into(), live_port: 5601, config, status: Status::Off, disk_gb: None }
        };
        let avds = [avd("car24", ""), avd("Pixel_9", "")];
        // Renamed in the launcher, it is still the same device.
        let devices = [made("My Pixel", Some("Pixel_9")), made("Pixel API 37", None)];
        assert_eq!(names(&avds, &devices), ["car24", "Pixel_9", "Pixel_API_37"]);
    }
}

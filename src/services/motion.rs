//! How the device is held and where it is: the accelerometer and GPS that Android reads through its pipes.

use std::sync::{Arc, Condvar, Mutex};
use std::thread;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

/// Sends bytes to the guest on an open pipe, from any thread. False once the guest is too far behind to take more.
pub type Push = Arc<dyn Fn(&[u8]) -> bool + Send + Sync>;

#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Fix {
    pub longitude: f64,
    pub latitude: f64,
    pub altitude: f64,
    pub satellites: u32,
    /// In knots.
    pub speed: f64,
}

/// What the console sets and the guest reads.
pub struct Motion {
    /// Whether the guest can feel it. A TV stands still, and its interface crashes on an upright screen.
    pub movable: bool,
    /// Acceleration in m/s², in the frame of the screen as it is built: y is up while it is upright.
    gravity: Mutex<[f64; 3]>,
    fix: Mutex<Option<Fix>>,
}

impl Motion {
    pub fn new(movable: bool) -> Self {
        // Held upright and leaning back a little, as in a hand.
        Self { movable, gravity: Mutex::new([0.0, 9.77622, 0.813417]), fix: Mutex::new(None) }
    }

    pub fn gravity(&self) -> [f64; 3] {
        *self.gravity.lock().unwrap()
    }

    pub fn set_gravity(&self, to: [f64; 3]) {
        *self.gravity.lock().unwrap() = to;
    }

    /// A quarter turn clockwise.
    pub fn rotate(&self) {
        let mut g = self.gravity.lock().unwrap();
        let [x, y, z] = *g;
        *g = [-y, x, z];
    }

    pub fn set_fix(&self, fix: Fix) {
        *self.fix.lock().unwrap() = Some(fix);
    }
}

/// A `qemud` message: its length in four hex digits, then the text.
fn message(text: &str) -> Vec<u8> {
    format!("{:04x}{text}", text.len()).into_bytes()
}

/// Shared by a pipe and the thread that feeds it.
struct Feed<T> {
    state: Mutex<(T, bool)>,
    changed: Condvar,
}

impl<T> Feed<T> {
    fn new(state: T) -> Arc<Self> {
        Arc::new(Self { state: Mutex::new((state, false)), changed: Condvar::new() })
    }

    fn edit(&self, change: impl FnOnce(&mut T)) {
        change(&mut self.state.lock().unwrap().0);
        self.changed.notify_all();
    }

    fn close(&self) {
        self.state.lock().unwrap().1 = true;
        self.changed.notify_all();
    }
}

struct Wanted {
    on: bool,
    every: Duration,
    /// The guest's clock in nanoseconds, and when it said so. Android 7 does not tell.
    clock: Option<(i64, Instant)>,
}

/// One open `sensors` pipe. The guest lists the sensors, switches them on, and then waits for readings.
pub struct Sensors {
    motion: Arc<Motion>,
    feed: Arc<Feed<Wanted>>,
    running: bool,
}

impl Sensors {
    pub fn new(motion: Arc<Motion>) -> Self {
        let every = Duration::from_millis(200);
        Self { motion, feed: Feed::new(Wanted { on: false, every, clock: None }), running: false }
    }

    pub fn command(&mut self, command: &str, push: &Push) {
        if command == "list-sensors" {
            // One bit for each sensor there is. The first is the accelerometer.
            push(&message(if self.motion.movable { "1" } else { "0" }));
        } else if command == "wake" {
            push(&message("wake"));
        } else if let Some(ms) = command.strip_prefix("set-delay:").and_then(|v| v.parse::<i64>().ok()) {
            // Faster than any app needs would only keep the guest busy.
            self.feed.edit(|w| w.every = Duration::from_millis(ms.clamp(20, 1000) as u64));
        } else if let Some(now) = command.strip_prefix("time:").and_then(|v| v.parse().ok()) {
            self.feed.edit(|w| w.clock = Some((now, Instant::now())));
        } else if let Some(on) = command.strip_prefix("set:acceleration:") {
            self.feed.edit(|w| w.on = on != "0");
            if !self.running && on != "0" {
                self.running = true;
                let (motion, feed, push) = (self.motion.clone(), self.feed.clone(), push.clone());
                thread::spawn(move || Self::run(&motion, &feed, &push));
            }
        }
    }

    fn run(motion: &Motion, feed: &Feed<Wanted>, push: &Push) {
        let mut st = feed.state.lock().unwrap();
        loop {
            while !st.0.on && !st.1 {
                st = feed.changed.wait(st).unwrap();
            }
            if st.1 {
                return;
            }
            let (every, clock) = (st.0.every, st.0.clock);
            drop(st);
            push(&Self::reading(motion.gravity(), clock));
            st = feed.state.lock().unwrap();
            if !st.1 {
                st = feed.changed.wait_timeout(st, every).unwrap().0;
            }
        }
    }

    fn reading([x, y, z]: [f64; 3], clock: Option<(i64, Instant)>) -> Vec<u8> {
        let mut out = message(&format!("acceleration:{x}:{y}:{z}"));
        if let Some((then, at)) = clock {
            out.extend(message(&format!("guest-sync:{}", then + at.elapsed().as_nanos() as i64)));
        }
        // Closes the set of readings.
        let now = SystemTime::now().duration_since(UNIX_EPOCH).unwrap_or_default();
        out.extend(message(&format!("sync:{}", now.as_micros())));
        out
    }
}

impl Drop for Sensors {
    fn drop(&mut self) {
        self.feed.close();
    }
}

/// One open `gps` pipe. It gets the position every second, in the sentences a real receiver writes, once there is one.
pub struct Gps(Arc<Feed<()>>);

impl Gps {
    pub fn new(motion: Arc<Motion>, push: Push) -> Self {
        let feed = Feed::new(());
        let ours = feed.clone();
        thread::spawn(move || {
            let mut st = ours.state.lock().unwrap();
            while !st.1 {
                drop(st);
                let fix = *motion.fix.lock().unwrap();
                if let Some(fix) = fix {
                    push(sentences(&fix, SystemTime::now()).as_bytes());
                }
                st = ours.state.lock().unwrap();
                if !st.1 {
                    st = ours.changed.wait_timeout(st, Duration::from_secs(1)).unwrap().0;
                }
            }
        });
        Self(feed)
    }
}

impl Drop for Gps {
    fn drop(&mut self) {
        self.0.close();
    }
}

/// The position as NMEA 0183. Every field of the second sentence is filled, or Android drops it. The altitude comes first: Android reports a position when it reads the second sentence.
fn sentences(fix: &Fix, now: SystemTime) -> String {
    let t = now.duration_since(UNIX_EPOCH).unwrap_or_default().as_secs() as libc::time_t;
    // SAFETY: both point to live values; gmtime_r keeps neither.
    let utc = unsafe {
        let mut tm = std::mem::zeroed();
        libc::gmtime_r(&t, &mut tm);
        tm
    };
    let time = format!("{:02}{:02}{:02}", utc.tm_hour, utc.tm_min, utc.tm_sec);
    let date = format!("{:02}{:02}{:02}", utc.tm_mday, utc.tm_mon + 1, utc.tm_year % 100);
    let angle = |v: f64, width: usize, sides: [char; 2]| {
        // In whole parts first, or 59.9999999 minutes would be written as 60.
        let parts = (v.abs() * 60e5).round() as u64;
        let (degrees, minutes) = (parts / 6_000_000, parts % 6_000_000);
        format!("{degrees:0width$}{:02}.{:05},{}", minutes / 100_000, minutes % 100_000, sides[(v < 0.0) as usize])
    };
    let place = format!("{},{}", angle(fix.latitude, 2, ['N', 'S']), angle(fix.longitude, 3, ['E', 'W']));
    let sentence = |body: String| format!("${body}*{:02X}\n", body.bytes().fold(0, |sum, b| sum ^ b));
    sentence(format!("GPGGA,{time},{place},1,{:02},1.0,{:.1},M,0.0,M,,", fix.satellites, fix.altitude))
        + &sentence(format!("GPRMC,{time},A,{place},{:.1},0.0,{date},0.0,E", fix.speed))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::mpsc::channel;

    #[test]
    fn a_position_becomes_receiver_sentences() {
        let fix = Fix { longitude: -87.2068, latitude: 14.0818, altitude: 990.0, satellites: 8, speed: 0.0 };
        let at = UNIX_EPOCH + Duration::from_secs(1_798_470_536);
        assert_eq!(
            sentences(&fix, at),
            "$GPGGA,150856,1404.90800,N,08712.40800,W,1,08,1.0,990.0,M,0.0,M,,*66\n\
             $GPRMC,150856,A,1404.90800,N,08712.40800,W,0.0,0.0,281226,0.0,E*66\n"
        );
        let edge = Fix { longitude: 9.99999999999, latitude: -0.5, ..fix };
        assert!(sentences(&edge, at).contains(",0030.00000,S,01000.00000,E,"));
    }

    #[test]
    fn readings_come_while_the_sensor_is_on() {
        let (tx, rx) = channel();
        let tx = Mutex::new(tx);
        let push: Push = Arc::new(move |data| tx.lock().unwrap().send(String::from_utf8(data.to_vec()).unwrap()).is_ok());
        let motion = Arc::new(Motion::new(true));
        let mut sensors = Sensors::new(motion.clone());
        let soon = Duration::from_secs(5);
        sensors.command("list-sensors", &push);
        assert_eq!(rx.recv_timeout(soon).unwrap(), "00011");
        motion.set_gravity([9.81, 0.0, 0.0]);
        sensors.command("set-delay:20", &push);
        sensors.command("set:acceleration:1", &push);
        let old = rx.recv_timeout(soon).unwrap();
        assert!(old.starts_with("0015acceleration:9.81:0:0") && old.contains("sync:") && !old.contains("guest-sync:"), "{old}");
        sensors.command("time:5000", &push);
        motion.rotate();
        let turned = std::iter::from_fn(|| rx.recv_timeout(soon).ok()).find(|r| r.contains("guest-sync:")).unwrap();
        assert!(turned.contains("acceleration:-0:9.81:0"), "{turned}");
        drop(sensors);
        // The thread ends and lets go of its end.
        drop(push);
        while rx.recv_timeout(soon).is_ok() {}
        assert_eq!(rx.recv_timeout(soon), Err(std::sync::mpsc::RecvTimeoutError::Disconnected));
    }
}

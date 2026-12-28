//! The control console that Google's emulator has, on the port below adb's. `adb emu ...` and tools built on it use it
//! to learn a device's name, turn it off, tilt it and place it on the map.

use std::fs::{self, OpenOptions};
use std::io::{self, BufRead, BufReader, Read, Write};
use std::net::{TcpListener, TcpStream};
use std::os::unix::fs::OpenOptionsExt;
use std::path::PathBuf;
use std::sync::Arc;
use std::thread;
use std::time::Duration;

use super::motion::{Fix, Motion};

pub struct Console {
    /// The name that `emulator -list-avds` gives this device.
    pub name: String,
    pub motion: Arc<Motion>,
    pub turn_off: Box<dyn Fn() + Send + Sync>,
}

enum Answer {
    Ok(String),
    No(&'static str),
    /// Say goodbye and hang up.
    Bye(&'static str),
}

/// Turns a device name into one that tools accept: they allow only these characters.
pub fn plain_name(name: &str) -> String {
    name.chars().map(|c| if c.is_ascii_alphanumeric() || "._-".contains(c) { c } else { '_' }).collect()
}

/// The secret in the user's home folder that shows a caller to be this user, as other users and web pages can reach
/// the port too. adb reads the same file. Made if there is none.
fn secret() -> io::Result<(PathBuf, String)> {
    let home = std::env::var_os("HOME").ok_or(io::ErrorKind::NotFound)?;
    let path = PathBuf::from(home).join(".emulator_console_auth_token");
    match OpenOptions::new().write(true).create_new(true).mode(0o600).open(&path) {
        Ok(mut file) => {
            let mut random = [0u8; 12];
            fs::File::open("/dev/urandom")?.read_exact(&mut random)?;
            file.write_all(random.map(|b| format!("{b:02x}")).concat().as_bytes())?;
        }
        Err(e) if e.kind() == io::ErrorKind::AlreadyExists => {}
        Err(e) => return Err(e),
    }
    let token = fs::read_to_string(&path)?.trim().to_owned();
    Ok((path, token))
}

/// Answers on `port` until the process ends.
pub fn listen(port: u16, console: Console) -> io::Result<()> {
    let listener = TcpListener::bind(("127.0.0.1", port))
        .map_err(|e| io::Error::new(e.kind(), format!("Another program is using port {port}. Pick another with --adb-port")))?;
    let (path, token) = secret()?;
    let console = Arc::new(console);
    thread::Builder::new().name("console".into()).spawn(move || {
        for stream in listener.incoming().flatten() {
            let (console, path, token) = (console.clone(), path.display().to_string(), token.clone());
            thread::spawn(move || console.talk(stream, &path, &token));
        }
    })?;
    Ok(())
}

impl Console {
    fn talk(&self, stream: TcpStream, path: &str, token: &str) -> io::Result<()> {
        stream.set_read_timeout(Some(Duration::from_secs(600)))?;
        let mut out = stream.try_clone()?;
        // adb looks for these two greetings, each ending in OK, and shows only what follows. An empty secret means that
        // the user switched the check off, and then there is only one.
        let mut known = token.is_empty();
        if !known {
            write!(
                out,
                "Android Console: Authentication required\r\nAndroid Console: type 'auth <auth_token>' to authenticate\r\n\
                 Android Console: you can find your <auth_token> in \r\n'{path}'\r\nOK\r\n"
            )?;
        } else {
            write!(out, "Android Console: type 'help' for a list of commands\r\nOK\r\n")?;
        }
        // Limited, so that a caller cannot fill the memory with one endless line.
        let mut lines = BufReader::new(stream.take(1 << 20));
        let mut line = String::new();
        while { line.clear(); lines.read_line(&mut line)? } > 0 {
            let words: Vec<&str> = line.split_whitespace().collect();
            let answer = match words[..] {
                [] => continue,
                ["quit" | "exit"] => return Ok(()),
                ["auth", given] if given == token => {
                    known = true;
                    Answer::Ok("Android Console: type 'help' for a list of commands\r\n".into())
                }
                // One guess for each connection.
                _ if !known => Answer::Bye("KO: authentication token does not match ~/.emulator_console_auth_token\r\n"),
                _ => self.run(&words),
            };
            match answer {
                Answer::Ok(text) => write!(out, "{text}OK\r\n")?,
                Answer::No(why) => write!(out, "KO: {why}\r\n")?,
                Answer::Bye(text) => return out.write_all(text.as_bytes()),
            }
        }
        Ok(())
    }

    fn run(&self, words: &[&str]) -> Answer {
        let numbers = |words: &[&str]| -> Option<Vec<f64>> {
            words.iter().map(|w| w.parse().ok().filter(|n: &f64| n.is_finite())).collect()
        };
        match words {
            ["help" | "h" | "?", ..] => Answer::Ok(
                "Android console commands of droidvm:\r\n\r\n    avd name\r\n    geo fix <longitude> <latitude> [<altitude> [<satellites> [<knots>]]]\r\n    \
                 kill\r\n    quit\r\n    rotate\r\n    sensor get acceleration\r\n    sensor set acceleration <x:y:z>\r\n\r\n"
                    .into(),
            ),
            ["avd", "name"] => Answer::Ok(format!("{}\r\n", self.name)),
            ["avd", "status"] => Answer::Ok("virtual device is running\r\n".into()),
            ["ping"] => Answer::Ok("I am alive!\r\n".into()),
            ["kill"] => {
                (self.turn_off)();
                Answer::Bye("OK: killing emulator, bye bye\r\n")
            }
            ["rotate"] | ["sensor", "set", ..] if !self.motion.movable => Answer::No("this device has no motion sensor"),
            ["rotate"] => {
                self.motion.rotate();
                Answer::Ok(String::new())
            }
            ["sensor", "get", "acceleration"] => {
                let [x, y, z] = self.motion.gravity();
                Answer::Ok(format!("acceleration = {x}:{y}:{z}\r\n"))
            }
            ["sensor", "set", "acceleration", value] => match numbers(&value.split(':').collect::<Vec<_>>()).as_deref() {
                Some(&[x, y, z]) => {
                    self.motion.set_gravity([x, y, z]);
                    Answer::Ok(String::new())
                }
                _ => Answer::No("give the acceleration as <x>:<y>:<z>"),
            },
            ["geo", "fix", rest @ ..] => match numbers(rest) {
                Some(n) if (2..=5).contains(&n.len()) && n[0].abs() <= 180.0 && n[1].abs() <= 90.0 => {
                    let or = |i: usize, usual: f64| n.get(i).copied().unwrap_or(usual);
                    self.motion.set_fix(Fix {
                        longitude: n[0],
                        latitude: n[1],
                        altitude: or(2, 0.0),
                        satellites: or(3, 12.0).clamp(1.0, 64.0) as u32,
                        speed: or(4, 0.0),
                    });
                    Answer::Ok(String::new())
                }
                _ => Answer::No("give the position as <longitude> <latitude>"),
            },
            _ => Answer::No("droidvm does not have this command, try 'help'"),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicU32, Ordering};

    fn ask(said: &str, token: &str) -> (String, Arc<Motion>, u32) {
        let (motion, off) = (Arc::new(Motion::new(true)), Arc::new(AtomicU32::new(0)));
        let count = off.clone();
        let turn_off = Box::new(move || {
            count.fetch_add(1, Ordering::SeqCst);
        });
        let console = Console { name: plain_name("My phone: 37"), motion: motion.clone(), turn_off };
        let listener = TcpListener::bind(("127.0.0.1", 0)).unwrap();
        let mut client = TcpStream::connect(listener.local_addr().unwrap()).unwrap();
        client.write_all(said.as_bytes()).unwrap();
        client.shutdown(std::net::Shutdown::Write).unwrap();
        console.talk(listener.accept().unwrap().0, "/home/x", token).unwrap();
        let mut heard = String::new();
        client.read_to_string(&mut heard).unwrap();
        (heard, motion, off.load(Ordering::SeqCst))
    }

    #[test]
    fn answers_as_adb_expects() {
        let (heard, ..) = ask("auth s3cret\navd name\nquit\n", "s3cret");
        // What adb does: skip two greetings and print the rest.
        assert_eq!(heard.splitn(3, "OK\r\n").nth(2), Some("My_phone__37\r\nOK\r\n"));
        let (heard, motion, off) = ask("auth s\nsensor set acceleration 9.81:0:0\nsensor set acceleration up\nevent mouse\n", "s");
        assert_eq!(motion.gravity(), [9.81, 0.0, 0.0]);
        assert_eq!((heard.matches("KO: ").count(), off), (2, 0));
        let (heard, _, off) = ask("auth s\nkill\navd name\n", "s");
        assert!(heard.ends_with("OK: killing emulator, bye bye\r\n"));
        assert_eq!(off, 1);
    }

    #[test]
    fn strangers_get_nothing() {
        for said in ["kill\n", "auth wrong\nkill\n", "POST / HTTP/1.1\nauth s\nkill\n"] {
            let (heard, _, off) = ask(said, "s");
            assert!(heard.contains("KO: "), "{heard}");
            assert_eq!(off, 0, "{said}");
        }
    }
}

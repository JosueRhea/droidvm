//! The phone's modem, as far as Android talks to it: AT commands, one per line.
//!
//! Old images have no other way to reach the internet than a mobile connection, and no clock but the network's. They
//! get a SIM card, a network, and a data connection that stands for the machine's network card. Newer ones do without.

use std::time::{SystemTime, UNIX_EPOCH};

use crate::devices::virtio::serial::SerialPeer;

pub struct Modem {
    buf: Vec<u8>,
    radio_on: bool,
    /// Whether there is a SIM card in the phone, and a network around it.
    sim: bool,
    /// Whether the network still has to tell the time.
    time_due: bool,
    connected: bool,
    apn: String,
    timezone: String,
    debug: bool,
}

const IMEI: &str = "358240051111110";
/// 310260 and the rest are the test network and card that Google's emulator has, which apps may know.
const IMSI: &str = "310260000000000";
const NETWORK: &str = "Android";

/// What a file on the SIM card is made of: one piece, or records of a fixed length.
enum SimFile {
    Whole(Vec<u8>),
    Records(usize, Vec<u8>),
}

fn sim_file(id: u32) -> Option<SimFile> {
    let padded = |text: &str, len: usize| {
        let mut data = text.as_bytes().to_vec();
        data.resize(len, 0xff);
        data
    };
    Some(match id {
        // The card's number, digits swapped in pairs.
        0x2fe2 => SimFile::Whole(vec![0x98, 0x10, 0x14, 0x30, 0x12, 0x11, 0x81, 0x15, 0x70, 0x02]),
        // How the card works: normally, with network codes of three digits.
        0x6fad => SimFile::Whole(vec![0, 0, 0, 3]),
        // The services on it.
        0x6f38 => SimFile::Whole(vec![0xff, 0x30, 0xff, 0xff, 0x3c, 0, 0x3c, 3, 0, 0x0c, 0, 0, 0xf0, 0x3f, 0]),
        // The provider's name, to be shown.
        0x6f46 => SimFile::Whole([vec![1], padded(NETWORK, 16)].concat()),
        // The phone's own number, 1-555-521-5554: a name, the length, the kind, and the digits swapped in pairs.
        0x6f40 => {
            let number = [7, 0x81, 0x51, 0x55, 0x25, 0x51, 0x55, 0xf4, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff];
            SimFile::Records(32, [padded("", 18), number.to_vec()].concat())
        }
        _ => return None,
    })
}

fn hex(data: &[u8]) -> String {
    data.iter().map(|b| format!("{b:02x}")).collect()
}

/// Reads from the SIM card: `command,file,p1,p2,length`.
fn sim_io(args: &str) -> String {
    let args: Vec<u32> = args.split(',').map_while(|a| a.trim().parse().ok()).collect();
    let &[command, id, p1, p2, len] = &args[..] else {
        return "+CME ERROR: 50\r".into();
    };
    let Some(file) = sim_file(id) else {
        return "+CRSM: 148,4\rOK\r".into(); // not found
    };
    let (record, data) = match &file {
        SimFile::Whole(data) => (0, data),
        SimFile::Records(len, data) => (*len, data),
    };
    let found = match command {
        // About the file.
        192 => {
            let size = (data.len() as u16).to_be_bytes();
            let name = (id as u16).to_be_bytes();
            let structure = (record > 0) as u8;
            Some(vec![0, 0, size[0], size[1], name[0], name[1], 4, 0, 0xaa, 0xaa, 0xaa, 1, 2, structure, record as u8])
        }
        176 => {
            let start = (p1 << 8 | p2) as usize;
            data.get(start..start + len as usize).map(Into::into)
        }
        178 if record > 0 && p1 > 0 => data.chunks(record).nth(p1 as usize - 1).map(Into::into),
        _ => None,
    };
    match found {
        Some(data) => format!("+CRSM: 144,0,{}\rOK\r", hex(&data)),
        None => "+CRSM: 106,130\rOK\r".into(),
    }
}

/// The time the way networks send it: UTC, then the zone's distance from it in quarters of an hour.
fn network_time(timezone: &str, now: i64) -> String {
    // SAFETY: plain calls that fill in what they are given.
    let (utc, local) = unsafe {
        let (mut utc, mut local) = (std::mem::zeroed::<libc::tm>(), std::mem::zeroed::<libc::tm>());
        libc::gmtime_r(&now, &mut utc);
        libc::localtime_r(&now, &mut local);
        (utc, local)
    };
    let quarters = local.tm_gmtoff / 900;
    format!(
        "%CTZV: {:02}/{:02}/{:02}:{:02}:{:02}:{:02}{}{}:{}:{}\r",
        utc.tm_year % 100,
        utc.tm_mon + 1,
        utc.tm_mday,
        utc.tm_hour,
        utc.tm_min,
        utc.tm_sec,
        if quarters < 0 { '-' } else { '+' },
        quarters.abs(),
        (local.tm_isdst > 0) as u8,
        timezone.replace('/', "!"),
    )
}

impl Modem {
    /// A phone without a SIM card.
    pub fn new(debug: bool) -> Self {
        Self {
            buf: Vec::new(),
            radio_on: true,
            sim: false,
            time_due: false,
            connected: false,
            apn: String::new(),
            timezone: String::new(),
            debug,
        }
    }

    pub fn with_network(timezone: String, debug: bool) -> Self {
        Self { sim: true, radio_on: false, time_due: true, timezone, ..Self::new(debug) }
    }

    fn time(&self) -> String {
        let now = SystemTime::now().duration_since(UNIX_EPOCH).map_or(0, |d| d.as_secs() as i64);
        network_time(&self.timezone, now)
    }

    fn answer(&mut self, cmd: &str) -> String {
        const OK: &str = "OK\r";
        const ERROR: &str = "ERROR\r";
        match cmd {
            "AT+CFUN?" => return format!("+CFUN: {}\r{OK}", self.radio_on as u8),
            "AT+CFUN=0" | "AT+CFUN=1" => {
                self.radio_on = cmd.ends_with('1');
                self.connected &= self.radio_on;
                self.time_due |= self.radio_on;
                return OK.into();
            }
            // The IMEI as bare digits. The guest rejects a "+CGSN:" prefix and then waits 3 s for a better answer.
            "AT+CGSN" | "AT+CGSN=2" => return format!("{}\r{OK}", if self.sim { IMEI } else { "000000000000000" }),
            _ => {}
        }
        if !self.sim {
            return match cmd {
                "AT+CPIN?" => "+CME ERROR: 10\r".into(), // SIM not inserted
                "AT+CSQ" => format!("+CSQ: 99,99\r{OK}"),
                _ => OK.into(),
            };
        }
        let on = self.radio_on;
        let info = |line: String| format!("{line}\r{OK}");
        match cmd {
            "AT+CPIN?" => info("+CPIN: READY".into()),
            "AT+CIMI" => info(IMSI.into()),
            // GSM; two systems it lacks; then LTE: strength, power, quality, noise. The rest is unknown.
            "AT+CSQ" if on => info(format!("+CSQ: 25,99,-1,-1,-1,-1,-1,31,80,8,200,{0},{0},{0}", i32::MAX)),
            "AT+CSQ" => info(format!("+CSQ: 99,99,-1,-1,-1,-1,-1,99,{0},{0},{0},{0},{0},{0}", i32::MAX)),
            // At home. 14 is LTE.
            "AT+CREG?" if on => info("+CREG: 2,1,\"3039\",\"0001b207\",14".into()),
            "AT+CGREG?" if on => info("+CGREG: 2,1,\"3039\",\"0001b207\",14".into()),
            "AT+CREG?" => info("+CREG: 2,0".into()),
            "AT+CGREG?" => info("+CGREG: 2,0".into()),
            "AT+COPS?" => info("+COPS: 0,0".into()),
            _ if cmd.starts_with("AT+COPS=3,0;") => {
                if !on {
                    return info("+COPS: 0\r+COPS: 0\r+COPS: 0".into());
                }
                let mut out = info(format!("+COPS: 0,0,\"{NETWORK}\"\r+COPS: 0,1,\"{NETWORK}\"\r+COPS: 0,2,\"310260\""));
                if std::mem::take(&mut self.time_due) {
                    out += &self.time();
                }
                out
            }
            _ if cmd.starts_with("AT+CRSM=") => sim_io(&cmd["AT+CRSM=".len()..]),
            _ if cmd.starts_with("AT+CGDCONT=1,") => {
                self.apn = cmd.split(',').nth(2).unwrap_or("").trim_matches('"').into();
                OK.into()
            }
            "ATD*99***1#" if on => {
                self.connected = true;
                // Again, because once Android knows the network's country it replaces the zone with a guess.
                format!("CONNECT\r{}", self.time())
            }
            "ATH" => {
                self.connected = false;
                OK.into()
            }
            "AT+CGACT?" => info(format!("+CGACT: 1,{}", self.connected as u8)),
            "AT+CGDCONT?" if self.apn.is_empty() => OK.into(),
            "AT+CGDCONT?" => info(format!("+CGDCONT: 1,\"IP\",\"{}\",\"10.0.2.15\",0,0", self.apn)),
            "AT+CSMS=1" => info("+CSMS: 1,1,1".into()),
            // Kinds of networks and calls that it does not have.
            _ if ["AT+CTEC", "AT+CCSS", "AT+WNAM", "AT+WRMP", "AT+WSOS", "AT+MAI", "AT+CSIM", "AT+CCHO", "AT+CGLA", "ATD"]
                .iter()
                .any(|c| cmd.starts_with(c)) =>
            {
                ERROR.into()
            }
            _ => OK.into(),
        }
    }
}

impl SerialPeer for Modem {
    fn receive(&mut self, data: &[u8]) -> Vec<u8> {
        let mut out = Vec::new();
        self.buf.extend_from_slice(data);
        while let Some(end) = self.buf.iter().position(|&b| b == b'\r') {
            let line: Vec<u8> = self.buf.drain(..=end).collect();
            let cmd = String::from_utf8_lossy(&line).trim().to_string();
            if cmd.is_empty() {
                continue;
            }
            let reply = self.answer(&cmd);
            if self.debug {
                eprintln!("[modem] {cmd:?} -> {reply:?}");
            }
            out.extend_from_slice(reply.as_bytes());
        }
        out
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn ask(m: &mut Modem, command: &str) -> String {
        String::from_utf8(m.receive(format!("{command}\r").as_bytes())).unwrap()
    }

    #[test]
    fn remembers_radio_power() {
        let mut m = Modem::new(false);
        assert_eq!(m.receive(b"AT+CGSN=2\r"), b"000000000000000\rOK\r");
        assert_eq!(m.receive(b"AT+CFUN=0\rAT+CF"), b"OK\r");
        assert_eq!(m.receive(b"UN?\r"), b"+CFUN: 0\rOK\r");
        assert_eq!(ask(&mut m, "AT+CPIN?"), "+CME ERROR: 10\r");
    }

    #[test]
    fn connects_once_the_radio_is_on() {
        let mut m = Modem::with_network("Asia/Tokyo".into(), false);
        assert_eq!(ask(&mut m, "AT+CREG?"), "+CREG: 2,0\rOK\r");
        assert_eq!(ask(&mut m, "ATD*99***1#"), "ERROR\r");
        ask(&mut m, "AT+CFUN=1");
        assert_eq!(ask(&mut m, "AT+CPIN?"), "+CPIN: READY\rOK\r");
        assert!(ask(&mut m, "AT+CREG?").starts_with("+CREG: 2,1,"));
        ask(&mut m, "AT+CGDCONT=1,\"IP\",\"internet\",,0,0");
        assert!(ask(&mut m, "ATD*99***1#").starts_with("CONNECT\r%CTZV: "));
        assert_eq!(ask(&mut m, "AT+CGACT?"), "+CGACT: 1,1\rOK\r");
        assert!(ask(&mut m, "AT+CGDCONT?").contains("\"internet\""));
        // The time comes after the network's name, once.
        let names = "AT+COPS=3,0;+COPS?;+COPS=3,1;+COPS?;+COPS=3,2;+COPS?";
        assert!(ask(&mut m, names).contains("%CTZV: ") && !ask(&mut m, names).contains("%CTZV: "));
    }

    #[test]
    fn tells_time_in_utc() {
        let time = network_time("America/New_York", 1_798_459_200);
        assert!(time.starts_with("%CTZV: 26/12/28:12:00:00") && time.ends_with(":America!New_York\r"), "{time}");
    }

    #[test]
    fn reads_the_sim_card() {
        assert_eq!(sim_io("192,12258,0,0,15"), "+CRSM: 144,0,0000000a2fe20400aaaaaa01020000\rOK\r");
        assert_eq!(sim_io("176,12258,0,0,10"), "+CRSM: 144,0,98101430121181157002\rOK\r");
        assert_eq!(sim_io("192,28480,0,0,15"), "+CRSM: 144,0,000000206f400400aaaaaa01020120\rOK\r");
        assert!(sim_io("178,28480,1,4,32").contains("0781515525"));
        assert_eq!(sim_io("192,28500,0,0,15"), "+CRSM: 148,4\rOK\r");
        assert_eq!(sim_io("176,12258,0,0,99"), "+CRSM: 106,130\rOK\r");
    }
}

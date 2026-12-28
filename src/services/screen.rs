//! The part of the gRPC service of Google's emulator that shows the screen: `getScreenshot` and `streamScreenshot` of
//! `emulator_controller.proto`. Tools that find an `emulator-NNNN` device take its picture from here.

use std::fs::{self, OpenOptions};
use std::future::poll_fn;
use std::io::{self, Read, Write};
use std::os::unix::fs::{DirBuilderExt, OpenOptionsExt};
use std::path::PathBuf;
use std::sync::atomic::{AtomicU32, Ordering};
use std::sync::Arc;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use bytes::Bytes;
use h2::server::{self, SendResponse};
use h2::{RecvStream, SendStream};
use http::{HeaderMap, HeaderValue, Request, Response};
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::Notify;
use tokio::time::{sleep_until, timeout, Instant};

use super::adb::Guest;
use crate::gfxstream::Gfxstream;

const SERVICE: &str = "/android.emulation.control.EmulatorController/";
/// How long the answer to "which way up is Android?" is good for while the picture changes.
const TURN_CHECK: Duration = Duration::from_millis(500);

// Status codes of gRPC.
const OK: u32 = 0;
const INVALID_ARGUMENT: u32 = 3;
const UNIMPLEMENTED: u32 = 12;
const UNAVAILABLE: u32 = 14;
const UNAUTHENTICATED: u32 = 16;

pub struct Screen {
    pub gfx: Arc<Gfxstream>,
    pub guest: Guest,
    /// Of the panel, which does not change when Android turns the picture.
    pub width: u32,
    pub height: u32,
    /// Quarter turns between the panel and what Android shows.
    pub turn: AtomicU32,
}

/// Tells other programs of this user how to reach the service. The file goes when this is dropped.
pub struct Announcement(PathBuf);

impl Drop for Announcement {
    fn drop(&mut self) {
        let _ = fs::remove_file(&self.0);
    }
}

fn announce(console_port: u16, grpc_port: u16, name: &str, token: &str) -> io::Result<Announcement> {
    let home = std::env::var_os("HOME").ok_or(io::ErrorKind::NotFound)?;
    let folder = PathBuf::from(home).join("Library/Caches/TemporaryItems/avd/running");
    fs::DirBuilder::new().recursive(true).mode(0o700).create(&folder)?;
    let path = folder.join(format!("pid_{}.ini", std::process::id()));
    // One that an earlier process with this number left behind may be readable by others.
    let _ = fs::remove_file(&path);
    let mut file = OpenOptions::new().write(true).create_new(true).mode(0o600).open(&path)?;
    write!(file, "port.serial={console_port}\navd.name={name}\ngrpc.port={grpc_port}\ngrpc.token={token}\n")?;
    Ok(Announcement(path))
}

/// Serves the screen on a free port until the process ends.
pub fn serve(screen: Screen, console_port: u16, name: &str) -> io::Result<Announcement> {
    let mut random = [0u8; 16];
    fs::File::open("/dev/urandom")?.read_exact(&mut random)?;
    let token = random.map(|b| format!("{b:02x}")).concat();
    let listener = std::net::TcpListener::bind(("127.0.0.1", 0))?;
    listener.set_nonblocking(true)?;
    let port = listener.local_addr()?.port();
    let runtime = tokio::runtime::Builder::new_current_thread().enable_all().build()?;
    let (screen, pass) = (Arc::new(screen), format!("Bearer {token}"));
    std::thread::Builder::new().name("screen".into()).spawn(move || {
        runtime.block_on(async move {
            let Ok(listener) = TcpListener::from_std(listener) else { return };
            loop {
                match listener.accept().await {
                    Ok((stream, _)) => {
                        tokio::spawn(talk(stream, screen.clone(), pass.clone()));
                    }
                    Err(_) => tokio::time::sleep(Duration::from_millis(100)).await,
                }
            }
        })
    })?;
    announce(console_port, port, name, &token)
}

async fn talk(stream: TcpStream, screen: Arc<Screen>, pass: String) -> Result<(), h2::Error> {
    let _ = stream.set_nodelay(true);
    let mut connection = server::handshake(stream).await?;
    while let Some(call) = connection.accept().await {
        let (request, respond) = call?;
        let known = request.headers().get("authorization").is_some_and(|given| given.as_bytes() == pass.as_bytes());
        tokio::spawn(answer(request, respond, screen.clone(), known));
    }
    Ok(())
}

async fn answer(request: Request<RecvStream>, mut respond: SendResponse<Bytes>, screen: Arc<Screen>, known: bool) -> Result<(), h2::Error> {
    let (head, body) = request.into_parts();
    let response = Response::builder().header("content-type", "application/grpc").body(()).expect("the header is valid");
    let mut out = respond.send_response(response, false)?;
    let status = if !known {
        UNAUTHENTICATED
    } else {
        match head.uri.path().strip_prefix(SERVICE) {
            Some(method @ ("getScreenshot" | "streamScreenshot")) => match message(body).await.as_deref().and_then(Wanted::read) {
                Some(wanted) => screen.send(&mut out, wanted, method == "streamScreenshot").await?,
                None => INVALID_ARGUMENT,
            },
            _ => UNIMPLEMENTED,
        }
    };
    let mut trailers = HeaderMap::new();
    trailers.insert("grpc-status", HeaderValue::from(status));
    out.send_trailers(trailers)
}

/// The one message that a caller sends, without the five bytes that gRPC puts in front.
async fn message(mut body: RecvStream) -> Option<Vec<u8>> {
    let mut all = Vec::new();
    while let Some(part) = body.data().await {
        let part = part.ok()?;
        let _ = body.flow_control().release_capacity(part.len());
        all.extend_from_slice(&part);
        // It is a handful of numbers.
        if all.len() > 4096 {
            return None;
        }
    }
    let length = u32::from_be_bytes(all.get(1..5)?.try_into().ok()?) as usize;
    (all[0] == 0 && all.len() == 5 + length).then(|| all.split_off(5))
}

#[derive(Clone, Copy, Debug, PartialEq)]
enum Format {
    Png,
    Rgba,
    Rgb,
}

/// `ImageFormat` of the .proto file.
#[derive(Clone, Copy, Debug, PartialEq)]
struct Wanted {
    format: Format,
    /// The picture has to fit in this. 0 is no limit.
    width: u32,
    height: u32,
}

impl Wanted {
    fn read(message: &[u8]) -> Option<Self> {
        let mut wanted = Self { format: Format::Png, width: 0, height: 0 };
        let mut rest = message;
        while !rest.is_empty() {
            let tag = varint(&mut rest)?;
            match (tag >> 3, tag & 7) {
                (1, 0) => {
                    wanted.format = match varint(&mut rest)? {
                        0 => Format::Png,
                        1 => Format::Rgba,
                        2 => Format::Rgb,
                        _ => return None,
                    }
                }
                (3, 0) => wanted.width = varint(&mut rest)?.try_into().ok()?,
                (4, 0) => wanted.height = varint(&mut rest)?.try_into().ok()?,
                (_, 0) => {
                    varint(&mut rest)?;
                }
                (_, 1) => rest = rest.get(8..)?,
                (_, 2) => {
                    let length = usize::try_from(varint(&mut rest)?).ok()?;
                    rest = rest.get(length..)?;
                }
                (_, 5) => rest = rest.get(4..)?,
                _ => return None,
            }
        }
        Some(wanted)
    }

    /// The largest size of the shape `width` x `height` that is not above what was asked for, nor above the original.
    fn fit(&self, width: u32, height: u32) -> (u32, u32) {
        let limit = |asked: u32, full: u32| if asked == 0 { 1.0 } else { f64::from(asked) / f64::from(full) };
        let scale = limit(self.width, width).min(limit(self.height, height)).min(1.0);
        let to = |full: u32| ((f64::from(full) * scale).round() as u32).max(1);
        (to(width), to(height))
    }
}

fn varint(from: &mut &[u8]) -> Option<u64> {
    let mut value = 0;
    for shift in (0..64).step_by(7) {
        let (&byte, rest) = from.split_first()?;
        *from = rest;
        value |= u64::from(byte & 0x7f) << shift;
        if byte < 0x80 {
            return Some(value);
        }
    }
    None
}

fn put_varint(to: &mut Vec<u8>, mut value: u64) {
    while value >= 0x80 {
        to.push(value as u8 | 0x80);
        value >>= 7;
    }
    to.push(value as u8);
}

fn put_number(to: &mut Vec<u8>, field: u64, value: u64) {
    put_varint(to, field << 3);
    put_varint(to, value);
}

fn put_bytes(to: &mut Vec<u8>, field: u64, bytes: &[u8]) {
    put_varint(to, field << 3 | 2);
    put_varint(to, bytes.len() as u64);
    to.extend_from_slice(bytes);
}

/// `Image` of the .proto file, with the five bytes that gRPC puts in front.
fn image(format: Format, turn: u32, width: u32, height: u32, pixels: &[u8], seq: u32) -> Vec<u8> {
    let png;
    let (code, data) = match format {
        Format::Png => {
            png = encode_png(width, height, pixels);
            (0, &png[..])
        }
        Format::Rgba => (1, pixels),
        Format::Rgb => (2, pixels),
    };
    let mut about = Vec::new();
    put_number(&mut about, 1, code);
    let mut rotation = Vec::new();
    put_number(&mut rotation, 1, turn.into());
    put_bytes(&mut about, 2, &rotation);
    put_number(&mut about, 3, width.into());
    put_number(&mut about, 4, height.into());

    let mut out = Vec::with_capacity(data.len() + 64);
    out.extend_from_slice(&[0; 5]);
    put_bytes(&mut out, 1, &about);
    put_number(&mut out, 2, width.into());
    put_number(&mut out, 3, height.into());
    put_bytes(&mut out, 4, data);
    put_number(&mut out, 5, seq.into());
    let now = SystemTime::now().duration_since(UNIX_EPOCH).unwrap_or_default();
    put_number(&mut out, 6, now.as_micros() as u64);
    let length = (out.len() - 5) as u32;
    out[1..5].copy_from_slice(&length.to_be_bytes());
    out
}

fn encode_png(width: u32, height: u32, rgb: &[u8]) -> Vec<u8> {
    let mut packed = flate2::write::ZlibEncoder::new(Vec::new(), flate2::Compression::fast());
    for row in rgb.chunks_exact(width as usize * 3) {
        // Each row starts with the number of its filter, here none.
        packed.write_all(&[0]).and_then(|()| packed.write_all(row)).expect("memory takes everything");
    }
    let packed = packed.finish().expect("memory takes everything");
    let mut header = [width.to_be_bytes(), height.to_be_bytes()].concat();
    header.extend_from_slice(&[8, 2, 0, 0, 0]);
    let mut out = b"\x89PNG\r\n\x1a\n".to_vec();
    for (kind, data) in [(b"IHDR", &header), (b"IDAT", &packed), (b"IEND", &Vec::new())] {
        out.extend_from_slice(&(data.len() as u32).to_be_bytes());
        out.extend_from_slice(kind);
        out.extend_from_slice(data);
        let mut sum = flate2::Crc::new();
        sum.update(kind);
        sum.update(data);
        out.extend_from_slice(&sum.sum().to_be_bytes());
    }
    out
}

impl Screen {
    /// Asks Android which way up it draws. True if that changed.
    async fn check_turn(self: &Arc<Self>) -> bool {
        let screen = self.clone();
        let turn = tokio::task::spawn_blocking(move || screen.guest.turn()).await;
        match turn {
            Ok(Some(turn)) => self.turn.swap(turn, Ordering::Relaxed) != turn,
            _ => false,
        }
    }

    async fn picture(self: &Arc<Self>, wanted: Wanted, seq: u32) -> Option<Vec<u8>> {
        let screen = self.clone();
        let take = move || {
            let turn = screen.turn.load(Ordering::Relaxed);
            let (width, height) = if turn % 2 == 0 { (screen.width, screen.height) } else { (screen.height, screen.width) };
            let (width, height) = wanted.fit(width, height);
            let channels = if wanted.format == Format::Rgba { 4 } else { 3 };
            let pixels = screen.gfx.screenshot(channels, width, height, turn)?;
            Some(image(wanted.format, turn, width, height, &pixels, seq))
        };
        tokio::task::spawn_blocking(take).await.ok()?
    }

    /// Sends the screen as it is now and, for a stream, again whenever it changes. Pictures that the caller has no time
    /// for are skipped.
    async fn send(self: &Arc<Self>, out: &mut SendStream<Bytes>, wanted: Wanted, stream: bool) -> Result<u32, h2::Error> {
        // An Android that does not answer, as while it starts, must not hold up its picture.
        let _ = timeout(Duration::from_secs(1), self.check_turn()).await;
        if !stream {
            return match self.picture(wanted, 0).await {
                Some(picture) => deliver(out, picture.into()).await.map(|_| OK),
                None => Ok(UNAVAILABLE),
            };
        }
        let mut frames = self.gfx.frames();
        let turned = Arc::new(Notify::new());
        let mut check_at: Option<Instant> = None;
        let mut checked = Instant::now();
        let mut seq = 0;
        loop {
            frames.skip();
            // There is none as long as nothing was drawn.
            if let Some(picture) = self.picture(wanted, seq).await {
                if !deliver(out, picture.into()).await? {
                    return Ok(OK);
                }
                seq += 1;
            }
            // Wait for something new to show.
            loop {
                tokio::select! {
                    gone = poll_fn(|cx| out.poll_reset(cx)) => return gone.map(|_| OK),
                    _ = turned.notified() => break,
                    () = sleep_until(check_at.unwrap_or(checked)), if check_at.is_some() => {
                        check_at = None;
                        checked = Instant::now();
                        let (screen, turned) = (self.clone(), turned.clone());
                        tokio::spawn(async move {
                            if screen.check_turn().await {
                                turned.notify_one();
                            }
                        });
                    }
                    () = frames.next() => {
                        // Android draws while it turns, so there is no need to ask when nothing is drawn.
                        check_at.get_or_insert(checked + TURN_CHECK);
                        break;
                    }
                }
            }
        }
    }
}

/// Sends all of `data` at the caller's pace. False if the caller hung up.
async fn deliver(out: &mut SendStream<Bytes>, mut data: Bytes) -> Result<bool, h2::Error> {
    while !data.is_empty() {
        out.reserve_capacity(data.len());
        match poll_fn(|cx| out.poll_capacity(cx)).await {
            Some(room) => {
                let part = data.split_to(room?.min(data.len()));
                out.send_data(part, false)?;
            }
            None => return Ok(false),
        }
    }
    Ok(true)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reads_what_the_caller_wants() {
        assert_eq!(Wanted::read(&[]), Some(Wanted { format: Format::Png, width: 0, height: 0 }));
        // RGB888, a rotation, 300 wide, 600 high, and a transport.
        let message = [0x08, 2, 0x12, 2, 0x08, 1, 0x18, 0xac, 0x02, 0x20, 0xd8, 0x04, 0x32, 0];
        assert_eq!(Wanted::read(&message), Some(Wanted { format: Format::Rgb, width: 300, height: 600 }));
        assert_eq!(Wanted::read(&message[..8]), None);
        assert_eq!(Wanted::read(&[0x12, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 1]), None);
    }

    #[test]
    fn keeps_the_shape() {
        let wanted = |width, height| Wanted { format: Format::Rgb, width, height };
        assert_eq!(wanted(0, 0).fit(1080, 2400), (1080, 2400));
        assert_eq!(wanted(1200, 1200).fit(1080, 2400), (540, 1200));
        assert_eq!(wanted(0, 600).fit(2400, 1200), (1200, 600));
        assert_eq!(wanted(9000, 9000).fit(1080, 2400), (1080, 2400));
    }

    #[test]
    fn frames_a_picture_for_grpc() {
        let out = image(Format::Rgb, 1, 2, 1, &[9, 8, 7, 6, 5, 4], 3);
        assert_eq!(u32::from_be_bytes(out[1..5].try_into().unwrap()) as usize, out.len() - 5);
        let start = [0x0a, 10, 0x08, 2, 0x12, 2, 0x08, 1, 0x18, 2, 0x20, 1, 0x10, 2, 0x18, 1, 0x22, 6, 9, 8, 7, 6, 5, 4, 0x28, 3, 0x30];
        assert_eq!(out[5..5 + start.len()], start);
    }
}

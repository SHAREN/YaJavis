//! Experimental, opt-in native media focus, independent of Alice VoiceInput.
//! The wire fields follow Quasar MediaRequest / AudioPlayerDescriptor /
//! AudioClientEvent. Physical firmware acceptance is required before enabling
//! by default. Never set global CurrentFocusedChannel or modify Master volume.
use std::{
    io::{self, Read, Write},
    net::{SocketAddr, TcpStream},
    path::PathBuf,
    time::{Duration, Instant},
};

const ADDRESS: &str = "127.0.0.1:9906";
pub const MARKER: &str = "experimental-native-audio-focus";
const LIMIT: usize = 1024 * 1024;
const TICK: Duration = Duration::from_millis(50);
const ACK_TIMEOUT: Duration = Duration::from_millis(450);

fn varint(mut v: u64, out: &mut Vec<u8>) {
    while v >= 128 {
        out.push(v as u8 | 128);
        v >>= 7;
    }
    out.push(v as u8);
}
fn number(out: &mut Vec<u8>, field: u64, value: u64) {
    varint(field << 3, out);
    varint(value, out);
}
fn bytes(out: &mut Vec<u8>, field: u64, value: &[u8]) {
    varint(field << 3 | 2, out);
    varint(value.len() as u64, out);
    out.extend(value);
}
fn descriptor(id: &str) -> Vec<u8> {
    let mut d = Vec::new();
    number(&mut d, 1, 2); // VOICE
    bytes(&mut d, 2, id.as_bytes());
    number(&mut d, 4, 1); // DIALOG_CHANNEL
    d
}
fn frame(id: &str, take: bool) -> Vec<u8> {
    let mut request = Vec::new();
    bytes(&mut request, 22, &descriptor(id));
    bytes(&mut request, if take { 8 } else { 7 }, &[]);
    let mut message = Vec::new();
    bytes(&mut message, 8, &request); // QuasarMessage.media_request
    let mut framed = (message.len() as u32).to_le_bytes().to_vec();
    framed.extend(message);
    framed
}

#[derive(Clone, Copy)]
enum Value<'a> {
    Number(u64),
    Bytes(&'a [u8]),
    Other,
}
fn consume<'a>(input: &mut &'a [u8], n: usize) -> Option<&'a [u8]> {
    let result = input.get(..n)?;
    *input = &input[n..];
    Some(result)
}
fn read_varint(input: &mut &[u8]) -> Option<u64> {
    let mut n = 0;
    for shift in (0..70).step_by(7) {
        let v = consume(input, 1)?[0];
        if shift == 63 && v > 1 {
            return None;
        }
        n |= u64::from(v & 127) << shift;
        if v < 128 {
            return Some(n);
        }
    }
    None
}
fn fields(mut input: &[u8]) -> Option<Vec<(u64, Value<'_>)>> {
    let mut result = Vec::new();
    while !input.is_empty() {
        if result.len() >= 1024 {
            return None;
        }
        let key = read_varint(&mut input)?;
        if key >> 3 == 0 {
            return None;
        }
        let value = match key & 7 {
            0 => Value::Number(read_varint(&mut input)?),
            1 => {
                consume(&mut input, 8)?;
                Value::Other
            }
            2 => {
                let n = usize::try_from(read_varint(&mut input)?).ok()?;
                Value::Bytes(consume(&mut input, n)?)
            }
            5 => {
                consume(&mut input, 4)?;
                Value::Other
            }
            _ => return None,
        };
        result.push((key >> 3, value));
    }
    Some(result)
}
fn get<'a>(fs: &[(u64, Value<'a>)], key: u64) -> Option<Value<'a>> {
    // Reject duplicate identity/confirmation fields rather than guessing.
    let mut hits = fs.iter().filter(|(k, _)| *k == key);
    let value = hits.next()?.1;
    if hits.next().is_some() {
        None
    } else {
        Some(value)
    }
}
fn get_number(fs: &[(u64, Value<'_>)], key: u64) -> Option<u64> {
    match get(fs, key)? {
        Value::Number(n) => Some(n),
        _ => None,
    }
}
fn get_bytes<'a>(fs: &[(u64, Value<'a>)], key: u64) -> Option<&'a [u8]> {
    match get(fs, key)? {
        Value::Bytes(v) => Some(v),
        _ => None,
    }
}
fn focus_event(payload: &[u8], id: &str) -> Option<bool> {
    let f = fields(payload)?;
    let event = if get_number(&f, 253) == Some(127) {
        get_bytes(&f, 252)?
    } else {
        get_bytes(&f, 127)?
    };
    let event = fields(event)?;
    if get_number(&event, 1) != Some(6) {
        return None;
    } // FOCUS_CHANGED
    let d = fields(get_bytes(&event, 4)?)?;
    if get_bytes(&d, 2)? != id.as_bytes()
        || get_number(&d, 1) != Some(2)
        || get_number(&d, 4) != Some(1)
    {
        return None;
    }
    match get_number(&event, 17)? {
        0 => Some(false),
        1 => Some(true),
        _ => None,
    }
}

struct Lease {
    socket: TcpStream,
    id: String,
    pending: Vec<u8>,
}
impl Lease {
    fn request(address: SocketAddr, id: String) -> io::Result<Self> {
        let socket = TcpStream::connect_timeout(&address, Duration::from_millis(150))?;
        socket.set_read_timeout(Some(TICK))?;
        socket.set_write_timeout(Some(Duration::from_millis(150)))?;
        // Construct before writing: even partial-write failure attempts release.
        let mut lease = Self {
            socket,
            id,
            pending: Vec::new(),
        };
        lease.socket.write_all(&frame(&lease.id, true))?;
        Ok(lease)
    }
    fn poll(&mut self) -> io::Result<Option<bool>> {
        let mut chunk = [0; 4096];
        match self.socket.read(&mut chunk) {
            Ok(0) => return Err(io::Error::from(io::ErrorKind::UnexpectedEof)),
            Ok(n) => self.pending.extend_from_slice(&chunk[..n]),
            Err(e)
                if matches!(
                    e.kind(),
                    io::ErrorKind::TimedOut | io::ErrorKind::WouldBlock
                ) => {}
            Err(e) => return Err(e),
        }
        let mut latest = None;
        while self.pending.len() >= 4 {
            let len = u32::from_le_bytes(self.pending[..4].try_into().unwrap()) as usize;
            if len > LIMIT {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidData,
                    "oversize media frame",
                ));
            }
            if self.pending.len() < 4 + len {
                break;
            }
            if let Some(value) = focus_event(&self.pending[4..4 + len], &self.id) {
                // A denial/revocation is terminal for this turn.
                if value == false || latest != Some(false) {
                    latest = Some(value);
                }
            }
            self.pending.drain(..4 + len);
        }
        Ok(latest)
    }
}
impl Drop for Lease {
    fn drop(&mut self) {
        let sent = self.socket.write_all(&frame(&self.id, false)).is_ok();
        log::info!("native_audio_focus event=release_sent ok={sent}");
        // No assertion that the firmware restored the music without hardware validation.
    }
}

/// A single worker owns its socket and lease. The callback returns None when
/// Engine is gone; Some(None) when idle; Some(Some(wake)) for an active turn.
/// No reconnect/reacquire after denial or loss until a new turn.
pub fn start(data: PathBuf, state: impl Fn() -> Option<Option<Instant>> + Send + 'static) {
    if !data.join(MARKER).is_file() {
        return;
    }
    if let Err(_) = std::thread::Builder::new()
        .name("native-audio-focus".into())
        .spawn(move || {
            run(ADDRESS.parse().expect("fixed loopback"), || {
                state().map(|active| {
                    if data.join(MARKER).is_file() {
                        active
                    } else {
                        None
                    }
                })
            });
        })
    {
        log::warn!("native_audio_focus event=worker_unavailable");
    }
}
fn run(address: SocketAddr, state: impl Fn() -> Option<Option<Instant>>) {
    let mut attempted = None;
    let mut serial = 0u64;
    let mut lease: Option<(Lease, Instant, bool)> = None;
    while let Some(active) = state() {
        if active.is_none() {
            lease = None;
        } else if active != attempted {
            lease = None;
            attempted = active;
            serial += 1;
            let id = format!("jarvis-dialog-{}-{serial}", std::process::id());
            match Lease::request(address, id) {
                Ok(l) => {
                    log::info!("native_audio_focus event=request_sent");
                    lease = Some((l, Instant::now(), false));
                }
                Err(_) => log::info!("native_audio_focus event=unavailable"),
            }
        }
        if let Some((l, at, granted)) = lease.as_mut() {
            let reason = match l.poll() {
                Ok(Some(true)) => {
                    if !*granted {
                        log::info!("native_audio_focus event=granted");
                    }
                    *granted = true;
                    None
                }
                Ok(Some(false)) => Some("denied_or_revoked"),
                Ok(None) if !*granted && at.elapsed() >= ACK_TIMEOUT => Some("unconfirmed"),
                Ok(None) => None,
                Err(_) => Some("connection_lost"),
            };
            if let Some(reason) = reason {
                log::info!("native_audio_focus event={reason}");
                lease = None;
            }
        } else {
            std::thread::sleep(TICK);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::net::TcpListener;
    fn event(id: &str, granted: bool, wrapped: bool) -> Vec<u8> {
        let mut e = Vec::new();
        number(&mut e, 1, 6);
        bytes(&mut e, 4, &descriptor(id));
        number(&mut e, 17, granted as u64);
        let mut b = Vec::new();
        if wrapped {
            bytes(&mut b, 252, &e);
            number(&mut b, 253, 127);
        } else {
            bytes(&mut b, 127, &e);
        }
        b
    }
    fn read_frame(s: &mut TcpStream) -> Vec<u8> {
        let mut h = [0; 4];
        s.read_exact(&mut h).unwrap();
        let mut b = vec![0; u32::from_le_bytes(h) as usize];
        s.read_exact(&mut b).unwrap();
        b
    }
    #[test]
    fn exact_wire_fields() {
        for take in [true, false] {
            let f = frame("jarvis-test", take);
            let msg = fields(&f[4..]).unwrap();
            let m = fields(get_bytes(&msg, 8).unwrap()).unwrap();
            assert!(get_bytes(&m, if take { 8 } else { 7 }).is_some());
            assert!(get(&m, 39).is_none());
            let d = fields(get_bytes(&m, 22).unwrap()).unwrap();
            assert_eq!(get_number(&d, 1), Some(2));
            assert_eq!(get_number(&d, 4), Some(1));
            assert_eq!(get_bytes(&d, 2), Some(b"jarvis-test".as_slice()));
        }
    }
    #[test]
    fn confirm_only_own_dialog() {
        for wrapped in [true, false] {
            assert_eq!(
                focus_event(&event("jarvis", true, wrapped), "jarvis"),
                Some(true)
            );
            assert_eq!(
                focus_event(&event("jarvis", false, wrapped), "jarvis"),
                Some(false)
            );
            assert_eq!(focus_event(&event("other", true, wrapped), "jarvis"), None);
        }
        assert_eq!(focus_event(&[0xff], "jarvis"), None);
    }
    fn id_from_request(payload: &[u8]) -> String {
        let msg = fields(payload).unwrap();
        let m = fields(get_bytes(&msg, 8).unwrap()).unwrap();
        let d = fields(get_bytes(&m, 22).unwrap()).unwrap();
        String::from_utf8(get_bytes(&d, 2).unwrap().to_vec()).unwrap()
    }
    fn send_event(s: &mut TcpStream, id: &str, granted: bool) {
        let p = event(id, granted, false);
        s.write_all(&(p.len() as u32).to_le_bytes()).unwrap();
        s.write_all(&p).unwrap();
    }
    #[test]
    fn worker_releases_on_stop_and_does_not_retry_revocation() {
        use std::sync::{Arc, Mutex};
        let server = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = server.local_addr().unwrap();
        let first = Instant::now();
        let state = Arc::new(Mutex::new(Some(Some(first))));
        let worker_state = state.clone();
        let worker = std::thread::spawn(move || run(addr, || *worker_state.lock().unwrap()));
        let (mut s, _) = server.accept().unwrap();
        s.set_read_timeout(Some(Duration::from_secs(3))).unwrap();
        let req = read_frame(&mut s);
        let id = id_from_request(&req);
        assert_eq!(req, frame(&id, true)[4..]);
        send_event(&mut s, &id, true);
        send_event(&mut s, &id, false);
        assert_eq!(read_frame(&mut s), frame(&id, false)[4..]);
        server.set_nonblocking(true).unwrap();
        std::thread::sleep(Duration::from_millis(180));
        assert_eq!(
            server.accept().unwrap_err().kind(),
            io::ErrorKind::WouldBlock
        );
        // Brief alarm/idle interval in the same turn must not retry a revoked lease.
        *state.lock().unwrap() = Some(None);
        std::thread::sleep(Duration::from_millis(100));
        *state.lock().unwrap() = Some(Some(first));
        std::thread::sleep(Duration::from_millis(100));
        assert_eq!(
            server.accept().unwrap_err().kind(),
            io::ErrorKind::WouldBlock
        );
        server.set_nonblocking(false).unwrap();
        *state.lock().unwrap() = Some(Some(Instant::now()));
        let (mut s, _) = server.accept().unwrap();
        s.set_read_timeout(Some(Duration::from_secs(3))).unwrap();
        let req = read_frame(&mut s);
        let second = id_from_request(&req);
        assert_ne!(id, second);
        send_event(&mut s, &second, true);
        *state.lock().unwrap() = Some(None);
        assert_eq!(read_frame(&mut s), frame(&second, false)[4..]);
        *state.lock().unwrap() = None;
        worker.join().unwrap();
    }
    #[test]
    fn worker_releases_when_confirmation_missing() {
        use std::sync::{Arc, Mutex};
        let server = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = server.local_addr().unwrap();
        let state = Arc::new(Mutex::new(Some(Some(Instant::now()))));
        let worker_state = state.clone();
        let worker = std::thread::spawn(move || run(addr, || *worker_state.lock().unwrap()));
        let (mut s, _) = server.accept().unwrap();
        s.set_read_timeout(Some(Duration::from_secs(3))).unwrap();
        let req = read_frame(&mut s);
        let id = id_from_request(&req);
        assert_eq!(read_frame(&mut s), frame(&id, false)[4..]);
        *state.lock().unwrap() = None;
        worker.join().unwrap();
    }
    #[test]
    fn fragmented_confirmation_and_release() {
        let server = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = server.local_addr().unwrap();
        let t = std::thread::spawn(move || {
            let (mut s, _) = server.accept().unwrap();
            s.set_read_timeout(Some(Duration::from_secs(2))).unwrap();
            assert_eq!(read_frame(&mut s), frame("jarvis", true)[4..]);
            let p = event("jarvis", true, true);
            let mut b = (p.len() as u32).to_le_bytes().to_vec();
            b.extend(p);
            s.write_all(&b[..2]).unwrap();
            std::thread::sleep(Duration::from_millis(70));
            s.write_all(&b[2..]).unwrap();
            assert_eq!(read_frame(&mut s), frame("jarvis", false)[4..]);
        });
        let mut l = Lease::request(addr, "jarvis".into()).unwrap();
        let end = Instant::now() + Duration::from_secs(1);
        loop {
            if l.poll().unwrap() == Some(true) {
                break;
            }
            assert!(Instant::now() < end);
        }
        drop(l);
        t.join().unwrap();
    }
}

//! Version 3 is shared with previously enrolled machines. Authenticate the
//! exact bytes on the wire; a non-canonical JSON encoding is still signed.
use hmac::{Hmac, Mac};
use serde_json::{Value, json};
use sha2::Sha256;
use std::io::{self, BufRead, BufReader, Read, Write};
type Tag = Hmac<Sha256>;
const LIMIT: usize = 8192;

pub struct Channel<S> {
    io: BufReader<S>,
    key: [u8; 32],
    seq: u64,
    host: bool,
}

fn bad() -> io::Error {
    io::ErrorKind::InvalidData.into()
}

impl<S: Read + Write> Channel<S> {
    pub fn pair(stream: S, key: [u8; 32], host: bool) -> io::Result<Self> {
        let mut ch = Self {
            io: BufReader::new(stream),
            key,
            seq: 0,
            host,
        };
        let mut nonce = [0; 32];
        getrandom::fill(&mut nonce).map_err(|_| bad())?;
        let own = json!(hex::encode(nonce));
        let (a, b) = if host {
            ch.send(&own)?;
            (own, ch.receive()?)
        } else {
            let a = ch.receive()?;
            ch.send(&own)?;
            (a, own)
        };
        let mut mac = Tag::new_from_slice(&key).map_err(|_| bad())?;
        mac.update(b"HV0");
        for n in [a, b] {
            let s = n
                .as_str()
                .filter(|s| s.len() == 64 && s.bytes().all(|c| c.is_ascii_hexdigit()))
                .ok_or_else(bad)?;
            mac.update(s.as_bytes());
        }
        ch.key = mac.finalize().into_bytes().into();
        Ok(ch)
    }

    fn mac(&self, host: bool, data: &[u8]) -> Tag {
        let mut tag = Tag::new_from_slice(&self.key).expect("fixed length HMAC");
        tag.update(if host { b"H" } else { b"G" });
        tag.update(&self.seq.to_be_bytes());
        tag.update(data);
        tag
    }

    pub fn send(&mut self, msg: &Value) -> io::Result<()> {
        let raw = serde_json::to_vec(msg)?;
        if raw.len() > LIMIT {
            return Err(bad());
        }
        let mut buf = hex::encode(self.mac(self.host, &raw).finalize().into_bytes()).into_bytes();
        buf.push(b' ');
        buf.extend(raw);
        buf.push(b'\n');
        self.io.get_mut().write_all(&buf)?;
        self.seq = self.seq.checked_add(1).ok_or_else(bad)?;
        Ok(())
    }

    pub fn receive(&mut self) -> io::Result<Value> {
        let mut buf = Vec::with_capacity(192);
        self.io
            .by_ref()
            .take((LIMIT + 66) as u64)
            .read_until(b'\n', &mut buf)?;
        if buf.pop() != Some(b'\n') || buf.get(64) != Some(&b' ') {
            return Err(bad());
        }
        let mut tag = [0; 32];
        hex::decode_to_slice(&buf[..64], &mut tag).map_err(|_| bad())?;
        self.mac(!self.host, &buf[65..])
            .verify_slice(&tag)
            .map_err(|_| bad())?;
        self.seq = self.seq.checked_add(1).ok_or_else(bad)?;
        Ok(serde_json::from_slice(&buf[65..])?)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::net::{TcpListener, TcpStream};

    #[test]
    fn pairing_and_signed_duplex_frames_work_with_fragmented_streams() {
        let l = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = l.local_addr().unwrap();
        let worker = std::thread::spawn(move || {
            let mut c = Channel::pair(TcpStream::connect(addr).unwrap(), [7; 32], false).unwrap();
            assert_eq!(c.receive().unwrap(), json!(["hello"]));
            c.send(&json!({"result":"在线"})).unwrap();
        });
        let mut c = Channel::pair(l.accept().unwrap().0, [7; 32], true).unwrap();
        c.send(&json!(["hello"])).unwrap();
        assert_eq!(c.receive().unwrap()["result"], "在线");
        assert!(c.send(&json!("x".repeat(8193))).is_err());
        worker.join().unwrap();
    }

    #[test]
    fn reject_wrong_pairing_key() {
        let l = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = l.local_addr().unwrap();
        let worker = std::thread::spawn(move || {
            assert!(Channel::pair(TcpStream::connect(addr).unwrap(), [8; 32], false).is_err());
        });
        assert!(Channel::pair(l.accept().unwrap().0, [7; 32], true).is_err());
        worker.join().unwrap();
    }
}

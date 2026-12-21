//! One file or directory per private SSH connection. Host and guest share
//! the same bounded framing and checksum checks. No archive extraction or
//! interpolation of user-supplied paths in the command line.
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use std::{
    fs::{self, File},
    io::{self, Read, Write},
    path::{Path, PathBuf},
};

type R<T> = Result<T, &'static str>;
const PATH: &str = "vm_file_path";
const EXISTS: &str = "vm_file_exists";
const IO: &str = "vm_file_io";
const WIRE: &str = "vm_file_connection";
const CHECK: &str = "vm_file_checksum";
const CHANGE: &str = "vm_file_changed";
const LIMIT: &str = "vm_file_limit";
const FRAME: usize = 32768;
const MAX_ENTRIES: u64 = 100_000;

pub(super) fn write_msg(out: &mut impl Write, value: Value) -> R<()> {
    let data = serde_json::to_vec(&value).map_err(|_| WIRE)?;
    if data.len() > FRAME {
        return Err(LIMIT);
    }
    out.write_all(&(data.len() as u32).to_be_bytes())
        .and_then(|_| out.write_all(&data))
        .and_then(|_| out.flush())
        .map_err(|_| WIRE)
}

pub(super) fn read_msg(input: &mut impl Read) -> R<Value> {
    let mut n = [0u8; 4];
    input.read_exact(&mut n).map_err(|_| WIRE)?;
    let size = u32::from_be_bytes(n) as usize;
    if !(1..=FRAME).contains(&size) {
        return Err(WIRE);
    }
    let mut data = vec![0u8; size];
    input.read_exact(&mut data).map_err(|_| WIRE)?;
    let v: Value = serde_json::from_slice(&data).map_err(|_| WIRE)?;
    if let Some(code) = v["error"].as_str() {
        return Err([PATH, EXISTS, IO, CHECK, CHANGE, LIMIT]
            .into_iter()
            .find(|s| *s == code)
            .unwrap_or(WIRE));
    }
    Ok(v)
}

fn component(s: &str) -> R<()> {
    let stem = s
        .split('.')
        .next()
        .unwrap_or("")
        .trim_end()
        .to_ascii_uppercase();
    let device = stem
        .strip_prefix("COM")
        .or_else(|| stem.strip_prefix("LPT"));
    if s.is_empty()
        || s.len() > 255
        || s.ends_with(['.', ' '])
        || s.chars()
            .any(|c| c.is_control() || r#"\/:*?"<>|"#.contains(c))
        || matches!(
            stem.as_str(),
            "NUL" | "PRN" | "CON" | "AUX" | "CONIN$" | "CONOUT$"
        )
        || device.is_some_and(|n| n.chars().count() == 1 && "0123456789¹²³".contains(n))
    {
        return Err(PATH);
    }
    Ok(())
}
fn join(root: &Path, relative: &str) -> R<PathBuf> {
    let mut path = root.to_owned();
    if !relative.is_empty() {
        for (depth, part) in relative.split('/').enumerate() {
            if depth >= 64 {
                return Err(LIMIT);
            }
            component(part)?;
            path.push(part);
        }
    }
    Ok(path)
}

fn item(path: &Path) -> R<fs::Metadata> {
    let m = fs::symlink_metadata(path).map_err(|_| IO)?;
    #[cfg(windows)]
    {
        use std::os::windows::fs::MetadataExt;
        if m.file_attributes() & 0x400 != 0 {
            return Err(PATH);
        }
    }
    if m.is_symlink() || !(m.is_file() || m.is_dir()) {
        return Err(PATH);
    }
    Ok(m)
}
fn check_path(path: &Path) -> R<()> {
    if !path.is_absolute()
        || path
            .components()
            .any(|c| matches!(c, std::path::Component::ParentDir))
    {
        return Err(PATH);
    }
    for a in path.ancestors() {
        item(a)?;
    }
    Ok(())
}

#[derive(Default, Debug, PartialEq)]
pub(super) struct Counts {
    pub files: u64,
    pub folders: u64,
    pub bytes: u64,
}
impl Counts {
    fn add(&mut self, dir: bool) -> R<()> {
        if self.files + self.folders >= MAX_ENTRIES {
            return Err(LIMIT);
        }
        if dir {
            self.folders += 1
        } else {
            self.files += 1
        }
        Ok(())
    }
    fn receipt(&self) -> Value {
        json!(["done", self.files, self.folders, self.bytes])
    }
}
fn pump(
    input: &mut impl Read,
    out: &mut impl Write,
    mut remaining: u64,
    counts: &mut Counts,
    progress: &mut impl FnMut(&Counts),
) -> R<[u8; 32]> {
    let mut digest = Sha256::new();
    let mut buf = vec![0; 128 * 1024];
    while remaining != 0 {
        let len = remaining.min(buf.len() as u64) as usize;
        input.read_exact(&mut buf[..len]).map_err(|_| IO)?;
        out.write_all(&buf[..len]).map_err(|_| IO)?;
        digest.update(&buf[..len]);
        remaining -= len as u64;
        counts.bytes = counts.bytes.checked_add(len as u64).ok_or(LIMIT)?;
        progress(counts);
    }
    Ok(digest.finalize().into())
}

fn emit(
    root: &Path,
    relative: &str,
    out: &mut impl Write,
    counts: &mut Counts,
    progress: &mut impl FnMut(&Counts),
) -> R<()> {
    let path = join(root, relative)?;
    let m = item(&path)?;
    counts.add(m.is_dir())?;
    if m.is_dir() {
        write_msg(out, json!(["dir", relative]))?;
        for e in fs::read_dir(path).map_err(|_| IO)? {
            let name = e
                .map_err(|_| IO)?
                .file_name()
                .into_string()
                .map_err(|_| PATH)?;
            component(&name)?;
            let child = if relative.is_empty() {
                name
            } else {
                format!("{relative}/{name}")
            };
            emit(root, &child, out, counts, progress)?;
        }
    } else {
        let mut f = File::open(path).map_err(|_| IO)?;
        write_msg(out, json!(["file", relative, m.len()]))?;
        let digest = pump(&mut f, out, m.len(), counts, progress)?;
        let after = f.metadata().map_err(|_| IO)?;
        if after.len() != m.len() || m.modified().ok() != after.modified().ok() {
            return Err(CHANGE);
        }
        out.write_all(&digest).map_err(|_| WIRE)?;
    }
    Ok(())
}

pub(super) fn send(
    src: &Path,
    input: &mut impl Read,
    out: &mut impl Write,
    mut progress: impl FnMut(&Counts),
) -> R<Counts> {
    check_path(src)?;
    let name = src.file_name().and_then(|n| n.to_str()).ok_or(PATH)?;
    component(name)?;
    write_msg(out, json!(["start", name]))?;
    if read_msg(input)? != "ready" {
        return Err(WIRE);
    }
    let mut counts = Counts::default();
    emit(src, "", out, &mut counts, &mut progress)?;
    write_msg(out, counts.receipt())?;
    if read_msg(input)? != counts.receipt() {
        return Err(CHECK);
    }
    Ok(counts)
}

fn accept(tmp: &Path, input: &mut impl Read, progress: &mut impl FnMut(&Counts)) -> R<Counts> {
    let mut counts = Counts::default();
    loop {
        let entry = read_msg(input)?;
        let first = counts.files + counts.folders == 0;
        if !first && entry == counts.receipt() {
            return Ok(counts);
        }
        let name = entry[1].as_str().ok_or(WIRE)?;
        if first != name.is_empty() {
            return Err(PATH);
        }
        let dest = join(tmp, name)?;
        match entry[0].as_str() {
            Some("dir") => {
                counts.add(true)?;
                fs::create_dir(dest).map_err(|_| IO)?;
            }
            Some("file") => {
                let size = entry[2].as_u64().ok_or(WIRE)?;
                counts.add(false)?;
                let mut file = File::create_new(dest).map_err(|_| IO)?;
                let digest = pump(input, &mut file, size, &mut counts, progress)?;
                let mut expected = [0; 32];
                input.read_exact(&mut expected).map_err(|_| WIRE)?;
                if expected != digest {
                    return Err(CHECK);
                }
                file.sync_all().map_err(|_| IO)?;
            }
            _ => return Err(WIRE),
        }
    }
}

fn publish(src: &Path, dst: &Path) -> R<()> {
    #[cfg(windows)]
    let ok = {
        use std::os::windows::ffi::OsStrExt;
        let wide = |p: &Path| p.as_os_str().encode_wide().chain([0]).collect::<Vec<_>>();
        // SAFETY: Both live buffers are NUL terminated. MoveFileW fails if
        // the destination exists, including a racing creator.
        unsafe {
            windows_sys::Win32::Storage::FileSystem::MoveFileW(
                wide(src).as_ptr(),
                wide(dst).as_ptr(),
            ) != 0
        }
    };
    #[cfg(target_os = "linux")]
    let ok = {
        use std::{ffi::CString, os::unix::ffi::OsStrExt};
        let from = CString::new(src.as_os_str().as_bytes()).map_err(|_| PATH)?;
        let to = CString::new(dst.as_os_str().as_bytes()).map_err(|_| PATH)?;
        // SAFETY: absolute C strings live through this no-replace rename.
        unsafe {
            libc::syscall(
                libc::SYS_renameat2,
                libc::AT_FDCWD,
                from.as_ptr(),
                libc::AT_FDCWD,
                to.as_ptr(),
                libc::RENAME_NOREPLACE,
            ) == 0
        }
    };
    if ok {
        Ok(())
    } else if io::Error::last_os_error().kind() == io::ErrorKind::AlreadyExists {
        Err(EXISTS)
    } else {
        Err(IO)
    }
}

pub(super) fn receive(
    parent: &Path,
    name: &str,
    input: &mut impl Read,
    out: &mut impl Write,
    mut progress: impl FnMut(&Counts),
) -> R<Counts> {
    check_path(parent)?;
    component(name)?;
    if !parent.is_dir() {
        return Err(PATH);
    }
    let dest = parent.join(name);
    match fs::symlink_metadata(&dest) {
        Ok(_) => return Err(EXISTS),
        Err(e) if e.kind() == io::ErrorKind::NotFound => {}
        _ => return Err(IO),
    }
    if read_msg(input)? != json!(["start", name]) {
        return Err(PATH);
    }
    let mut nonce = [0; 16];
    getrandom::fill(&mut nonce).map_err(|_| IO)?;
    let stage = parent.join(format!(".wpl-{}.part", hex::encode(nonce)));
    fs::create_dir(&stage).map_err(|_| IO)?;
    let tmp = stage.join("data");
    let received = (|| {
        write_msg(out, json!("ready"))?;
        let counts = accept(&tmp, input, &mut progress)?;
        publish(&tmp, &dest)?;
        Ok(counts)
    })();
    // The staging directory was freshly and exclusively allocated above.
    let _ = fs::remove_dir_all(stage);
    let counts = received?;
    write_msg(out, counts.receipt())?;
    Ok(counts)
}

#[cfg(target_os = "linux")]
pub fn guest() -> R<()> {
    let mut input = io::stdin().lock();
    let mut out = io::stdout().lock();
    let result = (|| {
        let request = read_msg(&mut input)?;
        let path = Path::new(request["path"].as_str().ok_or(PATH)?);
        match request["direction"].as_str() {
            Some("upload") => receive(
                path,
                request["name"].as_str().ok_or(PATH)?,
                &mut input,
                &mut out,
                |_| {},
            ),
            Some("download") => send(path, &mut input, &mut out, |_| {}),
            _ => Err(WIRE),
        }
    })();
    if let Err(e) = result {
        let _ = write_msg(&mut out, json!({"error":e}));
        return Err(e);
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Cursor;

    #[test]
    fn portable_names_cannot_escape_or_select_windows_devices() {
        let base = Path::new("fixture");
        for n in [
            "../escape",
            "/absolute",
            "dir//f",
            "a/./b",
            r"a\b",
            "D:host",
            "x:stream",
            "aux.txt",
            "LPT1",
            "nul .txt",
            "end.",
            "com².doc",
            "a\nb",
        ] {
            assert!(join(base, n).is_err(), "{n}");
        }
        assert!(join(base, "目录/空 格 ' $ .txt").is_ok());
        assert!(read_msg(&mut &u32::MAX.to_be_bytes()[..]).is_err());
    }
    #[test]
    fn checks_digest_before_publish_and_never_replaces_an_existing_target() {
        let dir = std::env::temp_dir().join(uuid::Uuid::new_v4().to_string());
        fs::create_dir(&dir).unwrap();
        let mut bytes = vec![];
        write_msg(&mut bytes, json!(["start", "data"])).unwrap();
        write_msg(&mut bytes, json!(["file", "", 3])).unwrap();
        bytes.extend(b"abc");
        let at = bytes.len();
        bytes.extend(Sha256::digest(b"abc"));
        write_msg(&mut bytes, json!(["done", 1, 0, 3])).unwrap();
        let attempt =
            |b: &[u8]| receive(&dir, "data", &mut Cursor::new(b), &mut Vec::new(), |_| {});
        assert!(attempt(&bytes[..at]).is_err());
        bytes[at] ^= 1;
        assert_eq!(attempt(&bytes), Err(CHECK));
        assert_eq!(fs::read_dir(&dir).unwrap().count(), 0);
        bytes[at] ^= 1;
        assert_eq!(attempt(&bytes).unwrap().bytes, 3);
        assert_eq!(attempt(&bytes), Err(EXISTS));
        fs::write(dir.join("late"), b"other").unwrap();
        assert!(publish(&dir.join("late"), &dir.join("data")).is_err());
        assert_eq!(fs::read(dir.join("data")).unwrap(), b"abc");
        fs::remove_dir_all(dir).unwrap();
    }
}

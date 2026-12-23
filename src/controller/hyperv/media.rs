//! The only supported input is the pinned Desktop release. Modify two
//! extents in a private copy. The unattended-install CD is generated locally.
use md5::Md5;
use serde_json::json;
use sha2::{Digest, Sha256};
use std::{
    fs::File,
    io::{Read, Seek, SeekFrom, Write},
    path::Path,
};

const HASH: &str = "601e30fbf5d97759367c632e2c33630665039b7e2158fd068403da3ccf1bda1f";
const SECTOR: usize = 2048;
const INVALID: &str = "vm_image_invalid";
const IO: &str = "vm_image_read";
#[cfg(windows)]
pub(super) const AGENT: &[u8] = include_bytes!(env!("HYPERV_GUEST"));
#[cfg(not(windows))]
const AGENT: &[u8] = &[];

fn extent(record: &[u8]) -> Result<(u64, usize), String> {
    let number = |i: usize| -> Result<u32, String> {
        let b = record.get(i..i + 8).ok_or(INVALID)?;
        let value = u32::from_le_bytes(b[..4].try_into().unwrap());
        if b[4..] != value.to_be_bytes() {
            return Err(INVALID.into());
        }
        Ok(value)
    };
    Ok((u64::from(number(2)?) * SECTOR as u64, number(10)? as usize))
}

fn read(file: &mut File, offset: u64, len: usize) -> Result<Vec<u8>, String> {
    if len > 16 * 1024 * 1024 {
        return Err(INVALID.into());
    }
    let mut data = vec![0; len];
    file.seek(SeekFrom::Start(offset))
        .and_then(|_| file.read_exact(&mut data))
        .map_err(|_| IO)?;
    Ok(data)
}

fn find(file: &mut File, path: &str) -> Result<(u64, Vec<u8>), String> {
    let pvd = read(file, 16 * SECTOR as u64, SECTOR)?;
    if &pvd[..7] != b"\x01CD001\x01" {
        return Err(INVALID.into());
    }
    let (mut pos, len) = extent(&pvd[156..])?;
    let mut data = read(file, pos, len)?;
    for part in path.split('/') {
        let mut i = 0;
        let mut found = None;
        while i < data.len() {
            let n = data[i] as usize;
            if n == 0 {
                i = (i / SECTOR + 1) * SECTOR;
                continue;
            }
            let item = data
                .get(i..i + n)
                .filter(|s| s.len() >= 34)
                .ok_or(INVALID)?;
            let name = item.get(33..33 + item[32] as usize).ok_or(INVALID)?;
            if name
                .strip_suffix(b";1")
                .unwrap_or(name)
                .eq_ignore_ascii_case(part.as_bytes())
            {
                if found.is_some() || item[25] & 128 != 0 {
                    return Err(INVALID.into());
                }
                found = Some(extent(item)?);
            }
            i += n;
        }
        let (off, len) = found.ok_or(INVALID)?;
        pos = off;
        data = read(file, off, len)?;
    }
    Ok((pos, data))
}

fn boot_copy(image: &Path, path: &Path) -> Result<(), String> {
    let mut input = File::open(image).map_err(|_| IO)?;
    let mut out = File::options()
        .create_new(true)
        .write(true)
        .read(true)
        .open(path)
        .map_err(|_| IO)?;
    let mut sha = Sha256::new();
    let mut buf = vec![0; 4 * 1024 * 1024];
    loop {
        let n = input.read(&mut buf).map_err(|_| IO)?;
        if n == 0 {
            break;
        }
        sha.update(&buf[..n]);
        out.write_all(&buf[..n]).map_err(|_| IO)?;
    }
    if hex::encode(sha.finalize()) != HASH {
        return Err(INVALID.into());
    }
    let (cfg, old) = find(&mut out, "boot/grub/grub.cfg")?;
    let (sums, mut checks) = find(&mut out, "md5sum.txt")?;
    let mut menu=b"set timeout=0\nset default=0\nmenuentry \"Install Ubuntu Desktop\" {\n set gfxpayload=keep\n linux /casper/vmlinuz autoinstall noprompt ---\n initrd /casper/initrd\n}\n".to_vec();
    if menu.len() > old.len() {
        return Err(INVALID.into());
    }
    menu.resize(old.len(), b'\n');
    // MD5 is required by the disc's own manifest, not used for authentication.
    let marker = format!("{:x}  ./boot/grub/grub.cfg", Md5::digest(&old));
    let mut hits = checks
        .windows(marker.len())
        .enumerate()
        .filter(|(_, v)| *v == marker.as_bytes());
    let i = hits.next().ok_or(INVALID)?.0;
    if hits.next().is_some() {
        return Err(INVALID.into());
    }
    checks[i..i + 32].copy_from_slice(hex::encode(Md5::digest(&menu)).as_bytes());
    for (pos, bytes) in [(cfg, menu), (sums, checks)] {
        out.seek(SeekFrom::Start(pos))
            .and_then(|_| out.write_all(&bytes))
            .map_err(|_| IO)?;
        if read(&mut out, pos, bytes.len())? != bytes {
            return Err(IO.into());
        }
    }
    out.sync_all().map_err(|_| IO.into())
}

fn both32(dst: &mut [u8], n: usize) {
    let n = n as u32;
    dst[..4].copy_from_slice(&n.to_le_bytes());
    dst[4..8].copy_from_slice(&n.to_be_bytes());
}
fn both16(dst: &mut [u8], n: u16) {
    dst[..2].copy_from_slice(&n.to_le_bytes());
    dst[2..4].copy_from_slice(&n.to_be_bytes());
}

// A single root directory, little/big endian path tables and Rock Ridge
// names. No installer command is passed through a shell.
fn record(name: &[u8], lba: usize, size: usize, dir: bool) -> Vec<u8> {
    let mut b = vec![0; 33 + name.len() + usize::from(name.len().is_multiple_of(2))];
    both32(&mut b[2..], lba);
    both32(&mut b[10..], size);
    b[18..25].copy_from_slice(&[126, 1, 1, 0, 0, 0, 0]);
    b[25] = if dir { 2 } else { 0 };
    both16(&mut b[28..], 1);
    b[32] = name.len() as u8;
    b[33..33 + name.len()].copy_from_slice(name);
    b
}

fn seed(files: &[(&str, &[u8])]) -> Vec<u8> {
    let sectors = 21
        + files
            .iter()
            .map(|(_, b)| b.len().div_ceil(SECTOR))
            .sum::<usize>();
    let mut image = vec![0; sectors * SECTOR];
    let p = &mut image[16 * SECTOR..17 * SECTOR];
    p[..7].copy_from_slice(b"\x01CD001\x01");
    p[8..72].fill(b' ');
    p[40..46].copy_from_slice(b"CIDATA");
    both32(&mut p[80..], sectors);
    both16(&mut p[120..], 1);
    both16(&mut p[124..], 1);
    both16(&mut p[128..], SECTOR as u16);
    both32(&mut p[132..], 10);
    p[140..144].copy_from_slice(&18u32.to_le_bytes());
    p[148..152].copy_from_slice(&19u32.to_be_bytes());
    p[156..190].copy_from_slice(&record(&[0], 20, SECTOR, true));
    p[156] = 34;
    p[190..813].fill(b' ');
    for date in p[813..881].as_chunks_mut::<17>().0 {
        date[..16].fill(b'0')
    }
    p[881] = 1;
    image[17 * SECTOR..17 * SECTOR + 7].copy_from_slice(b"\xffCD001\x01");
    image[18 * SECTOR..18 * SECTOR + 10].copy_from_slice(&[1, 0, 20, 0, 0, 0, 1, 0, 0, 0]);
    image[19 * SECTOR..19 * SECTOR + 10].copy_from_slice(&[1, 0, 0, 0, 0, 20, 0, 1, 0, 0]);
    let mut offset = 20 * SECTOR;
    let mut lba = 21;
    for (i, (name, bytes)) in [("", &[][..]), ("", &[][..])]
        .into_iter()
        .chain(files.iter().copied())
        .enumerate()
    {
        let mut rec = if i < 2 {
            record(&[i as u8], 20, SECTOR, true)
        } else {
            record(format!("FILE{i}.;1").as_bytes(), lba, bytes.len(), false)
        };
        if i == 0 {
            rec.extend_from_slice(b"SP\x07\x01\xbe\xef\x00ER\x12\x01\x0a\x00\x00\x01RRIP_1991A")
        }
        rec.extend_from_slice(b"PX\x24\x01");
        for value in [
            if i < 2 { 0o40755 } else { 0o100555 },
            if i < 2 { 2 } else { 1 },
            0,
            0,
        ] {
            let mut n = [0; 8];
            both32(&mut n, value);
            rec.extend(n);
        }
        if i >= 2 {
            rec.extend_from_slice(&[b'N', b'M', 5 + name.len() as u8, 1, 0]);
            rec.extend_from_slice(name.as_bytes());
            image[lba * SECTOR..lba * SECTOR + bytes.len()].copy_from_slice(bytes);
            lba += bytes.len().div_ceil(SECTOR);
        }
        if rec.len() % 2 == 1 {
            rec.push(0)
        }
        rec[0] = rec.len() as u8;
        assert!(offset + rec.len() <= 21 * SECTOR);
        image[offset..offset + rec.len()].copy_from_slice(&rec);
        offset += rec.len();
    }
    image
}

#[cfg(windows)]
pub(super) fn gpu_marker() -> Vec<u8> {
    let mut image = seed(&[("wpl-gpu", b"1")]);
    image[16 * SECTOR + 40..16 * SECTOR + 46].copy_from_slice(b"WPLGPU");
    image
}

fn answers(slot: u8, key: &[u8; 32]) -> Vec<u8> {
    let host = format!("wpl-{slot:02}");
    let meta = json!({"instance-id":format!("install-{}",uuid::Uuid::new_v4().simple()),"local-hostname":host});
    let data = json!({"autoinstall":{
        "version":1,"locale":"en_US.UTF-8","keyboard":{"layout":"us"},
        "refresh-installer":{"update":false},"source":{"id":"ubuntu-desktop","search_drivers":false},
        "apt":{"geoip":false,"fallback":"offline-install"},"storage":{"layout":{"name":"direct"}},
        "network":{"version":2,"ethernets":{"lab":{"match":{"name":"e*"},"dhcp4":false,"dhcp6":false,"accept-ra":false,"optional":true,"link-local":[]}}},
        "ssh":{"install-server":true,"allow-pw":false},
        "user-data":{"hostname":host,"users":[],"disable_root":true,"ssh_pwauth":false},
        "late-commands":[["mkdir","-p","/run/wpl-media"],["mount","-o","ro,exec","/dev/disk/by-label/CIDATA","/run/wpl-media"],
            ["/run/wpl-media/agent","install",slot.to_string()],["umount","/run/wpl-media"]],
        "error-commands":[["sync"],["poweroff"]],"shutdown":"poweroff"
    }});
    seed(&[
        ("meta-data", meta.to_string().as_bytes()),
        ("user-data", format!("#cloud-config\n{data}").as_bytes()),
        ("agent", AGENT),
        ("key", key),
    ])
}

pub(super) fn prepare(root: &Path, image: &Path, slot: u8) -> Result<(), String> {
    boot_copy(image, &root.join("install.iso"))?;
    let mut key = [0; 32];
    getrandom::fill(&mut key).map_err(|_| IO)?;
    let iso = answers(slot, &key);
    for (name, bytes) in [
        ("pairing.key", key.as_slice()),
        ("answers.iso", iso.as_slice()),
    ] {
        let mut file = File::create_new(root.join(name)).map_err(|_| IO)?;
        file.write_all(bytes)
            .and_then(|_| file.sync_all())
            .map_err(|_| IO)?;
    }
    Ok(())
}

#[cfg(all(test, windows))]
mod tests {
    use super::*;
    #[test]
    fn rejected_image_never_modifies_the_source() {
        let base = std::env::temp_dir().join(format!("invalid-iso-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir(&base).unwrap();
        let input = base.join("source.iso");
        std::fs::write(&input, b"invalid image").unwrap();
        assert_eq!(prepare(&base, &input, 1).unwrap_err(), INVALID);
        assert_eq!(std::fs::read(&input).unwrap(), b"invalid image");
        assert!(!base.join("pairing.key").exists());
        std::fs::remove_dir_all(base).unwrap();
    }

    #[test]
    fn seed_has_static_amd64_agent_and_no_script_interpreter() {
        assert_eq!(&AGENT[..5], b"\x7fELF\x02");
        assert_eq!(&AGENT[18..20], &62u16.to_le_bytes());
        let start = u64::from_le_bytes(AGENT[32..40].try_into().unwrap()) as usize;
        let len = u16::from_le_bytes(AGENT[54..56].try_into().unwrap()) as usize;
        let count = u16::from_le_bytes(AGENT[56..58].try_into().unwrap()) as usize;
        for i in 0..count {
            let offset = start + len * i;
            assert_ne!(AGENT[offset..offset + 4], 3u32.to_le_bytes()); // PT_INTERP
        }
        let iso = answers(7, &[99; 32]);
        let base = 16 * SECTOR;
        assert_eq!(&iso[base + 40..base + 46], b"CIDATA");
        let cfg = String::from_utf8_lossy(&iso[21 * SECTOR..23 * SECTOR]);
        assert!(cfg.contains("wpl-07") && cfg.contains("/run/wpl-media/agent"));
        assert!(!cfg.contains("python") && !cfg.contains("/bin/sh"));
        assert_eq!(&iso[23 * SECTOR..23 * SECTOR + AGENT.len()], AGENT);
        assert_eq!(&iso[iso.len() - SECTOR..][..32], &[99; 32]);
    }

    #[test]
    #[ignore = "requires the Windows libarchive reader"]
    fn independent_reader_sees_rock_ridge_names_and_exact_contents() {
        use std::process::Command;
        let p = std::env::temp_dir().join(format!("wpl-{}.iso", uuid::Uuid::new_v4()));
        std::fs::write(&p, answers(7, &[91; 32])).unwrap();
        let read = |name: &str| {
            Command::new(crate::host::system_directory().unwrap().join("tar.exe"))
                .arg("-xOf")
                .arg(&p)
                .arg(name)
                .output()
                .unwrap()
        };
        let agent = read("agent");
        let key = read("key");
        let user = read("user-data");
        let meta = read("meta-data");
        std::fs::remove_file(p).unwrap();
        for item in [&agent, &key, &user, &meta] {
            assert!(
                item.status.success(),
                "{}",
                String::from_utf8_lossy(&item.stderr)
            )
        }
        assert_eq!(agent.stdout.len(), AGENT.len());
        assert!(agent.stdout == AGENT);
        assert_eq!(key.stdout, [91; 32]);
        assert!(user.stdout.starts_with(b"#cloud-config\n"));
        assert_eq!(
            serde_json::from_slice::<serde_json::Value>(&meta.stdout).unwrap()["local-hostname"],
            "wpl-07"
        );
    }
}

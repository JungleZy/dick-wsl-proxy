//! Intentionally separate from the hardware catalog. Preference is per VM,
//! preparation is per installed kernel/driver, and assignment is per boot.
use super::{
    Link, Registration, Target,
    desktop::{self, settings::Profile},
    event, json, login, media, native, record_phase, save, tools,
};
use sha2::{Digest, Sha256};
use std::{
    fs::{self, File},
    io::{BufRead, BufReader, Read, Write},
    path::{Path, PathBuf},
    process::Stdio,
    time::UNIX_EPOCH,
};
use winreg::{RegKey, enums::HKEY_LOCAL_MACHINE};

pub(super) mod host;

const INSTALL: &[u8] = concat!(
    include_str!("gpu/desktop.py"),
    "\n",
    include_str!("gpu/install.py")
)
.as_bytes();
const READY: &str = "gpu-ready.json";
const HOST: &str = "vm_gpu_host";
const PREPARE: &str = "vm_gpu_prepare";

struct Adapter {
    pci: String,
    driver: PathBuf,
}

impl Adapter {
    fn find() -> native::R<Self> {
        let display = RegKey::predef(HKEY_LOCAL_MACHINE).open_subkey(
            r"SYSTEM\CurrentControlSet\Control\Class\{4d36e968-e325-11ce-bfc1-08002be10318}",
        )?;
        let mut found = vec![];
        let store = PathBuf::from(std::env::var_os("SystemRoot").ok_or(HOST)?)
            .join(r"System32\DriverStore\FileRepository");
        for key in display
            .enum_keys()
            .flatten()
            .filter(|k| k.len() == 4 && k.bytes().all(|b| b.is_ascii_digit()))
        {
            let sub = display.open_subkey(key)?;
            let Ok(id) = sub.get_value::<String, _>("MatchingDeviceId") else {
                continue;
            };
            let pci = id.to_ascii_uppercase().replace('\\', "#");
            if !pci.starts_with("PCI#VEN_8086&DEV_") {
                continue;
            }
            let Ok(files) = sub.get_value::<Vec<String>, _>("UserModeDriverName") else {
                continue;
            };
            let Some(driver) = files
                .iter()
                .map(Path::new)
                .filter_map(Path::parent)
                .find(|p| {
                    p.parent() == Some(store.as_path()) && p.join("libigd12umd64.so").is_file()
                })
            else {
                continue;
            };
            found.push(Self {
                pci,
                driver: driver.to_owned(),
            });
        }
        native::ensure(
            found.len() == 1,
            "need exactly one supported Intel display driver",
        )?;
        Ok(found.remove(0))
    }

    fn matches(&self, id: &str) -> bool {
        let id = id.to_ascii_uppercase();
        id.strip_prefix(r"\\?\")
            .and_then(|name| name.strip_prefix(&self.pci))
            .is_some_and(|rest| rest.starts_with(['&', '#']) && rest.ends_with(r"\GPUPARAV"))
    }
}

fn version(kernel: &[u8]) -> Option<&str> {
    if kernel.get(514..518)? != b"HdrS" {
        return None;
    }
    let start = 512 + usize::from(u16::from_le_bytes(kernel.get(526..528)?.try_into().ok()?));
    let word = kernel.get(start..)?.split(|b| *b == b' ').next()?;
    let v = std::str::from_utf8(word).ok()?;
    (v.len() <= 80
        && v.ends_with("-microsoft-standard-WSL2")
        && v.bytes()
            .all(|b| b.is_ascii_alphanumeric() || b".-_".contains(&b)))
    .then_some(v)
}

struct Package {
    kernel: String,
    id: String,
    manifest: Vec<u8>,
    files: Vec<PathBuf>,
}

impl Package {
    fn local() -> native::R<Self> {
        let display = Adapter::find()?;
        let wsl = PathBuf::from(std::env::var_os("ProgramFiles").ok_or(HOST)?).join("WSL");
        let image = wsl.join(r"tools\kernel");
        let mut prefix = [0u8; 32768];
        File::open(&image)?.read_exact(&mut prefix)?;
        let kernel = version(&prefix).ok_or(HOST)?.to_owned();
        let mut files = vec![image, wsl.join(r"tools\artifacts.vhd")];
        for lib in ["libd3d12.so", "libd3d12core.so", "libdxcore.so"] {
            files.push(wsl.join("lib").join(lib));
        }
        let mut drivers = vec![];
        for item in fs::read_dir(&display.driver)? {
            let path = item?.path();
            if path
                .file_name()
                .and_then(|s| s.to_str())
                .is_some_and(|s| s.starts_with("lib") && s.contains(".so"))
            {
                drivers.push(path);
            }
        }
        drivers.sort();
        files.extend(drivers);
        let mut entries = vec![];
        for path in &files {
            let meta = path.symlink_metadata()?;
            native::ensure(
                meta.is_file() && (1..=1024 * 1024 * 1024).contains(&meta.len()),
                HOST,
            )?;
            entries.push(json!([
                path.file_name().and_then(|s| s.to_str()).ok_or(HOST)?,
                meta.len(),
                meta.modified()?.duration_since(UNIX_EPOCH)?.as_millis()
            ]));
        }
        let driver = display
            .driver
            .file_name()
            .and_then(|s| s.to_str())
            .ok_or(HOST)?;
        let manifest =
            serde_json::to_vec(&json!({"version":kernel,"driver":driver,"files":entries}))?;
        let id = hex::encode(
            Sha256::new()
                .chain_update(INSTALL)
                .chain_update(&manifest)
                .finalize(),
        );
        Ok(Self {
            kernel,
            id,
            manifest,
            files,
        })
    }

    fn install(&self, t: &Target, p: &Profile, run: &str) -> native::R<()> {
        let command = format!(
            r#"/usr/bin/sudo -k -S -p "" -- /usr/bin/timeout 480 /usr/bin/python3 -I -c 'import hashlib,sys
print("ready",flush=True)
data=sys.stdin.buffer.read({})
if hashlib.sha256(data).hexdigest() != "{}": sys.exit(1)
exec(compile(data,"gpu/install.py","exec"))'"#,
            INSTALL.len(),
            hex::encode(Sha256::digest(INSTALL))
        );
        let mut child = tools::ssh(t, run)?
            .arg(command)
            .stderr(Stdio::null())
            .spawn()?;
        let result = (|| -> native::R<()> {
            let mut input = child.stdin.take().ok_or(PREPARE)?;
            let mut lines = BufReader::new(child.stdout.take().ok_or(PREPARE)?.take(256)).lines();
            writeln!(input, "{}", p.password)?;
            native::ensure(
                lines.next().and_then(Result::ok).as_deref() == Some("ready"),
                PREPARE,
            )?;
            input.write_all(INSTALL)?;
            input.write_all(&self.manifest)?;
            input.write_all(b"\n")?;
            for path in &self.files {
                std::io::copy(&mut File::open(path)?, &mut input)?;
            }
            input.flush()?;
            let message = lines.next().and_then(Result::ok);
            if let Some(step) = message.as_deref().and_then(|s| s.strip_prefix("failed "))
                && matches!(
                    step,
                    "layout" | "transfer" | "modules" | "graphics" | "grub"
                )
            {
                event("gpu_prepare_failed", json!({"step":step}));
            }
            native::ensure(message.as_deref() == Some("installed"), PREPARE)
        })();
        if result.is_err() {
            let _ = child.kill();
        }
        let status = child.wait()?;
        result?;
        native::ensure(status.success(), PREPARE)
    }
}

fn receipt(t: &Target, package: &Package) -> serde_json::Value {
    json!({"vm_id":t.vm_id, "kernel":package.kernel, "package":package.id})
}

fn ready(t: &Target, package: &Package) -> bool {
    fs::read(t.root.join(READY))
        .ok()
        .and_then(|data| serde_json::from_slice::<serde_json::Value>(&data).ok())
        == Some(receipt(t, package))
}

fn approved(t: &Target, kernel: &str) -> native::R<bool> {
    let package = Package::local()?;
    Ok(package.kernel == kernel && ready(t, &package))
}

pub(super) fn prepare(
    t: &Target,
    reg: &Registration,
    p: &mut Profile,
    run: &str,
) -> Result<(), String> {
    if reg.machine.as_ref().is_none_or(|r| r.slot == 0) {
        return Err(HOST.into());
    }
    let package = Package::local().map_err(|_| HOST)?;
    for file in [READY, "gpu-boot.iso"] {
        desktop::catalog::check_location(&t.root.join(file))?;
    }
    if !ready(t, &package) {
        let temp = uuid::Uuid::new_v4().simple().to_string()[..12].to_owned();
        event("gpu_prepare", json!({"network":"isolated"}));
        record_phase(t, &temp, "starting")?;
        let link = Link::open(&t.root, reg, &temp, None, true).inspect_err(|why| {
            if why == "uac_cancelled" {
                let _ = record_phase(t, &temp, "idle");
            }
        })?;
        let result = (|| -> Result<(), String> {
            link.expect(json!(["isolated"]))?;
            login::prepare(t, p, &link, &temp)?;
            package.install(t, p, &temp).map_err(|_| PREPARE)?;
            link.expect(json!(["isolated"]))
        })();
        link.close()?;
        record_phase(t, &temp, "idle")?;
        result?;
        save(&t.root, READY, receipt(t, &package))?;
    }
    let path = t.root.join("gpu-boot.iso");
    let bytes = media::gpu_marker();
    if !path.try_exists().map_err(|_| PREPARE)? {
        File::create_new(&path)
            .and_then(|mut f| f.write_all(&bytes).and_then(|_| f.sync_all()))
            .map_err(|_| PREPARE)?;
    }
    if fs::read(path).map_err(|_| PREPARE)? != bytes {
        return Err(PREPARE.into());
    }
    File::create_new(t.root.join(format!("{run}.gpu")))
        .and_then(|mut f| f.write_all(package.kernel.as_bytes()))
        .map_err(|_| PREPARE)?;
    event("gpu_ready", json!({"kernel":package.kernel}));
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn display_matching_rejects_intel_compute_devices_and_partial_ids() {
        let display = Adapter {
            pci: "PCI#VEN_8086&DEV_1234".into(),
            driver: PathBuf::new(),
        };
        assert!(display.matches(r"\\?\PCI#VEN_8086&DEV_1234&SUBSYS_1111#1#{0000}\GPUPARAV"));
        assert!(!display.matches(r"\\?\PCI#VEN_8086&DEV_1235&SUBSYS_1111#1#{0000}\GPUPARAV"));
        assert!(!display.matches(r"\\?\PCI#VEN_8086&DEV_12345#1#{0000}\GPUPARAV"));
        assert!(!display.matches(r"\\?\PCI#VEN_8086&DEV_1234#1#{0000}\OTHER"));
    }

    #[test]
    fn boot_header_is_bounded_and_requires_a_wsl_release_name() {
        let header = |name: &str| {
            let mut h = vec![0; 600];
            h[514..518].copy_from_slice(b"HdrS");
            h[526..528].copy_from_slice(&88u16.to_le_bytes());
            h.extend_from_slice(name.as_bytes());
            h.push(b' ');
            h
        };
        let release = "6.18.1-microsoft-standard-WSL2";
        assert_eq!(version(&header(release)), Some(release));
        assert!(version(&header("7.0-generic")).is_none());
        assert!(version(&header("../6-microsoft-standard-WSL2")).is_none());
        assert!(version(&[0; 128]).is_none());
    }

    #[test]
    fn marker_is_non_bootable_and_distinct_from_cloud_init() {
        let marker = media::gpu_marker();
        assert_eq!(&marker[16 * 2048 + 40..16 * 2048 + 46], b"WPLGPU");
        assert_eq!(marker[17 * 2048], 255);
        assert!(!marker.windows(6).any(|w| w == b"CIDATA"));
    }
}

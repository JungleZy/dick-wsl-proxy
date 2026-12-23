//! Reserve a fresh slot and publish its identity only after a verified
//! offline installation. No user credentials enter installation media.
use super::{MachineRecord, REG, Registration, STATE, Target, event, json, login, media, save};
use serde::{Deserialize, Serialize};
use std::{
    fs::{self, File},
    path::{Path, PathBuf},
};
use wsl_proxyctl::hyperv_desktop::catalog::{self, Spec};
const IO: &str = "vm_creation_io";
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Request {
    spec: Spec,
    image: PathBuf,
    #[serde(default)]
    install_parent: Option<PathBuf>,
    account: login::Form,
    // Clients predating this option have not requested system changes.
    #[serde(default)]
    optimize_ubuntu: bool,
    #[serde(default)]
    gpu_p: bool,
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct Pending {
    pub spec: Spec,
    pub slot: u8,
    pub install_parent: Option<PathBuf>,
    pub run: String,
    pub owner: u32,
    #[serde(default)]
    pub copy_slot: Option<u8>,
}
pub(super) const PENDING: &str = "pending-create.json";
pub(super) const POLICY: &str = "common-policy.json";

pub(super) fn save_gpu(t: &Target, enabled: bool) -> Result<(), String> {
    catalog::check_location(&t.root.join(catalog::GPU_SETTINGS))?;
    save(
        &t.root,
        catalog::GPU_SETTINGS,
        catalog::GpuSettings {
            vm_id: t.vm_id.clone(),
            enabled,
        },
    )
}

pub(super) fn installed_policy() -> Result<Option<PathBuf>, String> {
    wsl_proxyctl::deployment::installed_policy(&wsl_proxyctl::paths::data_dir()?)
}

pub(super) fn common_policy() -> Result<PathBuf, String> {
    let dir = wsl_proxyctl::paths::data_dir()?;
    if wsl_proxyctl::deployment::unified(&dir)? {
        return Ok(dir.join(wsl_proxyctl::deployment::STORE));
    }
    if let Some(first) = Target::load()? {
        let r: Registration =
            serde_json::from_slice(&fs::read(first.root.join(REG)).map_err(|_| IO)?)
                .map_err(|_| "vm_registration_invalid")?;
        if r.vm_id != first.vm_id {
            return Err("vm_identity_changed".into());
        }
        return Ok(r.profile);
    }
    // A split installation can keep its shared policy outside the application
    // directory even after the original single-VM registration is deleted.
    let policy = catalog::pool()?.join(POLICY);
    if policy.try_exists().map_err(|_| IO)? {
        return serde_json::from_slice::<PathBuf>(&fs::read(policy).map_err(|_| IO)?)
            .ok()
            .filter(|path| path.is_absolute())
            .ok_or_else(|| "vm_registration_invalid".into());
    }
    Ok(wsl_proxyctl::paths::data_dir()?.join("desktop.sqlite"))
}

pub(super) fn lock_pool(pool: &Path) -> Result<File, String> {
    fs::create_dir_all(pool).map_err(|_| IO)?;
    let lock = File::options()
        .write(true)
        .read(true)
        .create(true)
        .truncate(false)
        .open(pool.join("create.lock"))
        .map_err(|_| IO)?;
    lock.try_lock().map_err(|_| "vm_create_busy")?;
    Ok(lock)
}

pub(super) fn execute(pool: PathBuf) -> Result<(), String> {
    if pool != catalog::pool()? || pool.is_symlink() {
        return Err("vm_root_invalid".into());
    }
    let req: Request = login::input()?;
    req.spec.validate()?;
    req.account.validate_new()?;
    if !req.image.is_absolute()
        || !req.image.is_file()
        || req.image.is_symlink()
        || !req
            .image
            .extension()
            .is_some_and(|e| e.eq_ignore_ascii_case("iso"))
    {
        return Err("vm_image_read".into());
    }
    let _lock = lock_pool(&pool)?;
    let list = catalog::catalog()?;
    if list
        .iter()
        .any(|e| e.spec.name.eq_ignore_ascii_case(&req.spec.name))
    {
        return Err("vm_duplicate_name".into());
    }
    let slot = (1..=catalog::MAX_SLOT)
        .find(|&i| !pool.join(catalog::folder(i)).exists())
        .ok_or("vm_slots_full")?;
    let index = pool.join(catalog::folder(slot));
    let run = uuid::Uuid::new_v4().simple().to_string()[..12].to_owned();
    let mut reg = Registration {
        vm_id: String::new(),
        machine: None,
        profile: common_policy()?,
        proxy_ready: false,
        database: false,
        protocol: req.account.residential.protocol,
    };
    if !req.account.residential.is_blank() {
        reg.with_proxy(&req.account.residential)?;
    }
    let root = catalog::reserve_location(slot, &req.spec, req.install_parent.as_deref(), &list)?;
    let result = (|| -> Result<(), String> {
        event("preparing_media", json!({"slot":slot}));
        media::prepare(&root, &req.image, slot)?;
        let pending = Pending {
            spec: req.spec.clone(),
            slot,
            install_parent: req.install_parent.clone(),
            run: run.clone(),
            owner: std::process::id(),
            copy_slot: None,
        };
        save(&index, PENDING, &pending)?;
        event("installing", json!({"slot":slot}));
        let installed = super::provision::launch(&root, &pending);
        let _ = fs::remove_file(index.join(PENDING));
        installed?;
        let id = fs::read_to_string(root.join("created.id")).map_err(|_| "vm_provision_failed")?;
        let rec = MachineRecord {
            spec: req.spec,
            slot,
            vm_id: id.trim().to_owned(),
            install_parent: req.install_parent,
        };
        let target = rec.target()?;
        if list.iter().any(|e| e.target.vm_id == target.vm_id) {
            return Err("vm_identity_changed".into());
        }
        reg.vm_id = target.vm_id.clone();
        reg.machine = Some(rec.clone());
        reg.check(&root)?;
        // Publish the new identity only after Hyper-V confirmed Off and all
        // per-VM material is present. The original pointer is never rewritten.
        File::create_new(root.join("hyperv.lock")).map_err(|_| IO)?;
        File::create_new(root.join(format!("{run}.finished"))).map_err(|_| IO)?;
        save(
            &root,
            STATE,
            json!({"phase":"idle","vm_id":target.vm_id,"run":run}),
        )?;
        if req.gpu_p {
            save_gpu(&target, true)?;
        }
        if req.optimize_ubuntu {
            save(
                &root,
                super::desktop::UBUNTU_SETUP,
                json!({"vm_id":target.vm_id,"status":"pending"}),
            )?;
        }
        save(&root, REG, &reg)?;
        let configured = login::configure(&target, reg, req.account);
        save(&root, catalog::RECORD, &rec)?;
        if index != root {
            save(&index, catalog::RECORD, &rec)?;
        }
        #[cfg(windows)]
        super::schedule::notice(
            &target,
            &run,
            "管理",
            if configured.is_ok() {
                "信息"
            } else {
                "警告"
            },
            if configured.is_ok() {
                "虚拟机已创建"
            } else {
                "虚拟机已创建，账号配置未完成"
            },
        );
        event(
            "created",
            json!({"vm_id":target.vm_id,"slot":slot,"configured":configured.is_ok()}),
        );
        configured
    })();
    // Only our private copies, never the input ISO or another VM's disk.
    for name in ["install.iso", "answers.iso"] {
        if root.join("created.id").is_file() || !root.join("lab.vhdx").exists() {
            let _ = fs::remove_file(root.join(name));
        }
    }
    if result.is_err() && !root.join("created.id").exists() {
        // Keep the diagnostic log, but do not count failed attempts as VMs.
        if !root.join("lab.vhdx").exists() {
            let _ = fs::rename(&root, root.with_file_name(format!("failed-{run}")));
            if index != root {
                let _ = fs::remove_dir(&index);
            }
        }
    }
    result
}

#[cfg(test)]
mod tests {
    use super::*;
    #[cfg(windows)]
    #[test]
    #[ignore = "requires the supported local Desktop ISO and space for a private copy"]
    fn custom_location_prepares_real_media_without_host_provisioning() {
        let image = PathBuf::from(std::env::var_os("WPL_TEST_UBUNTU_ISO").unwrap());
        let root = std::env::temp_dir().join(format!("虚拟机 文件-{}", uuid::Uuid::new_v4()));
        fs::create_dir(&root).unwrap();
        let result = media::prepare(&root, &image, 7);
        let ready = ["answers.iso", "install.iso", "pairing.key"]
            .iter()
            .all(|n| root.join(n).is_file());
        fs::remove_dir_all(&root).unwrap();
        result.unwrap();
        assert!(ready)
    }
}

//! Only perform maintenance while both the machine and catalog are locked.
//! The elevated worker validates the registered VM and touches host resources.
//! Settings, receipts and guest credentials stay with the interactive owner.
use super::{
    Action, Link, MachineRecord, REG, Registration, STATE, Target,
    delete::{self, disk, elevation},
    desktop::{
        self,
        catalog::{self, Spec},
    },
    event, json, login,
    native::*,
    save, snapshot,
};
use serde::{Deserialize, Serialize};
use std::{fs, path::Path};
use uuid::Uuid;
use wmi::IWbemClassWrapper as Object;

const PLAN: &str = "hardware.pending.json";
const COMMIT: &str = "hardware.applied.json";
const GROW: &str = "grow.pending.json";
const UNSAFE: &str = "vm_hardware_unsafe";
const PENDING: &str = "vm_hardware_pending";

#[derive(Serialize, Deserialize, PartialEq, Debug)]
#[serde(deny_unknown_fields)]
struct Plan {
    before: Spec,
    after: Spec,
    #[serde(default)]
    gpu_p: Option<bool>,
}

impl Plan {
    fn validate(&self, original: &Spec) -> Result<(), String> {
        self.before.validate()?;
        self.after.validate()?;
        if &self.before != original || self.after.name != self.before.name {
            return Err("vm_session_changed".into());
        }
        if self.after.disk_gb < self.before.disk_gb {
            return Err("vm_disk_shrink".into());
        }
        Ok(())
    }
}

fn read_plan(root: &Path) -> Result<Plan, String> {
    serde_json::from_slice(&fs::read(root.join(PLAN)).map_err(|_| PENDING)?)
        .map_err(|_| PENDING.into())
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Applied {
    vm_id: String,
    run: String,
    plan: Plan,
}

// The host is already verified. Replay metadata only, even if a previous
// write made it to one catalog copy but never reached the other.
fn publish(t: &Target, run: &str, receipt: &Applied) -> Result<(), String> {
    if receipt.vm_id != t.vm_id || receipt.run != run || !desktop::run_id(run) {
        return Err("vm_session_changed".into());
    }
    let root = &t.root;
    let plan = &receipt.plan;
    plan.validate(&plan.before)?;
    let read = |path: &Path| -> Result<serde_json::Value, String> {
        catalog::check_location(path)?;
        serde_json::from_slice(&fs::read(path).map_err(|_| PENDING)?).map_err(|_| PENDING.into())
    };
    let mut registration = read(&root.join(REG))?;
    let current: Registration =
        serde_json::from_value(registration.clone()).map_err(|_| PENDING)?;
    current.check(root)?;
    let mut record = current.machine.ok_or(UNSAFE)?;
    let mut updated = record.clone();
    updated.spec = plan.after.clone();
    let index = catalog::pool()?.join(catalog::folder(record.slot));
    if record.target()? != *t
        || current.vm_id != t.vm_id
        || updated.target()? != *t
        || (record.spec != plan.before && record.spec != plan.after)
    {
        return Err(UNSAFE.into());
    }
    record.spec = plan.before.clone();
    for dir in [root, &index] {
        let local: MachineRecord =
            serde_json::from_value(read(&dir.join(catalog::RECORD))?).map_err(|_| PENDING)?;
        if local != record && local != updated {
            return Err(UNSAFE.into());
        }
    }
    if let Some(enabled) = plan.gpu_p {
        super::create::save_gpu(t, enabled)?;
    }
    // Preserve additional fields written by earlier installers.
    registration["machine"]["spec"] = json!(plan.after);
    save(root, REG, registration)?;
    save(root, catalog::RECORD, &updated)?;
    if index != *root {
        save(&index, catalog::RECORD, &updated)?;
    }
    if root.join(PLAN).try_exists().map_err(|_| PENDING)? {
        fs::remove_file(root.join(PLAN)).map_err(|_| PENDING)?;
    }
    fs::remove_file(root.join(COMMIT)).map_err(|_| PENDING.into())
}

pub(super) fn resume(t: &Target, run: &str) -> Result<(), String> {
    let path = t.root.join(COMMIT);
    if path.try_exists().map_err(|_| PENDING)? {
        catalog::check_location(&path)?;
        let _lock = super::create::lock_pool(&catalog::pool()?)?;
        let receipt: Applied =
            serde_json::from_slice(&fs::read(path).map_err(|_| PENDING)?).map_err(|_| PENDING)?;
        publish(t, run, &receipt)?;
    }
    Ok(())
}

fn request(t: &Target, run: &str, resize: bool) -> Result<(), String> {
    let path = argument(&t.root)?;
    let flag = if resize { " --resize" } else { "" };
    let cmd = format!(
        "hyperv --root \"{path}\" --expected-vm {} --expected-run {run} maintenance-host {}{flag}",
        t.vm_id,
        std::process::id()
    );
    match elevation::launch(&cmd)? {
        0 => Ok(()),
        43 => Err(PENDING.into()),
        44 => Err("vm_hardware_inventory".into()),
        45 => Err("vm_hardware_drift".into()),
        _ => Err(UNSAFE.into()),
    }
}

fn hardware(h: &HyperV, cfg: &Object) -> R<(Object, Object, u64, Memory)> {
    let cpu = one(h.parts(cfg, "Msvm_ProcessorSettingData")?)?;
    let ram = one(h.parts(cfg, "Msvm_MemorySettingData")?)?;
    let n = cpu.value::<u64>("VirtualQuantity")?;
    let memory = Memory::read(&ram)?;
    Ok((cpu, ram, n, memory))
}

fn apply(t: &Target, run: &str, owner: u32, resize: bool, code: &mut u8) -> R<()> {
    ensure(
        crate::host::elevated() && desktop::run_id(run),
        "invalid request",
    )?;
    let process = elevation::initiator(owner).map_err(|_| "wrong owner")?;
    let root = &t.root;
    let locked = || -> R<()> {
        ensure(
            elevation::locked(&catalog::pool()?.join("create.lock"))
                && elevation::locked(&root.join("hyperv.lock"))
                && elevation::exit_code(&process, 0)?.is_none()
                && !root.join(desktop::DELETING).try_exists()?,
            "owner lost",
        )
    };
    locked()?;
    let entry = t.registered()?;
    let reg: Registration = serde_json::from_slice(&fs::read(root.join(REG))?)?;
    delete::check_registration(&entry, &reg, Some(run))?;
    ensure(entry.slot != 0, "legacy machine")?;
    *code = 44;
    let disk_id = delete::offline_disk(&entry)?;
    let path = root.join("lab.vhdx");
    let capacity = disk::size(&path).map_err(|_| "disk unavailable")?;
    let h = HyperV::connect()?;
    let vm = h.find(VM, Uuid::parse_str(&t.vm_id)?, &entry.spec.name)?;
    let cfg = h.assert_machine(&vm, root, &entry.spec.name)?;
    ensure(
        vm.state()? == 3 && !h.linked(&h.port(&cfg)?, delete::switch_id(&entry)?)?,
        "not offline",
    )?;
    *code = 45;
    let (cpu, ram, n, current_memory) = hardware(&h, &cfg)?;
    let old = &entry.spec;
    let plan = if resize {
        catalog::check_location(&root.join(PLAN))?;
        let p = read_plan(root)?;
        p.validate(old)?;
        p
    } else {
        Plan {
            before: old.clone(),
            after: old.clone(),
            gpu_p: None,
        }
    };
    let new = &plan.after;
    let cores = u64::from(new.cpus);
    let memory = current_memory.planned(old, new)?;
    let size = u64::from(new.disk_gb) << 30;
    ensure(
        [cores, u64::from(old.cpus)].contains(&n)
            && [size, u64::from(old.disk_gb) << 30].contains(&capacity),
        "offline hardware drift",
    )?;
    if !resize {
        return Ok(());
    }
    locked()?;
    *code = 43;
    super::gpu::host::disable_secure(&h, &vm)?;
    let mut changes = Vec::new();
    if n != cores {
        cpu.put_property("VirtualQuantity", cores)?;
        changes.push(cpu);
    }
    if current_memory != memory {
        memory.write(&ram)?;
        changes.push(ram);
    }
    if !changes.is_empty() {
        h.resources("ModifyResourceSettings", None, &changes)?;
    }
    let (_, _, actual_cpu, actual_ram) = hardware(&h, &h.settings(&vm)?)?;
    ensure(
        actual_cpu == cores && actual_ram == memory,
        "hardware changes not confirmed",
    )?;
    locked()?;
    ensure(delete::offline_disk(&entry)? == disk_id, "disk changed")?;
    if size > capacity {
        disk::expand(&path, disk_id, capacity, size).map_err(|_| "expansion failed")?;
    }
    ensure(
        disk::size(&path).map_err(|_| "disk unavailable")? == size,
        "disk size mismatch",
    )
}

pub(super) fn elevated(t: Target, run: Option<&str>, owner: u32, resize: bool) -> u8 {
    let mut code = 42;
    match apply(&t, run.unwrap_or_default(), owner, resize, &mut code) {
        Ok(()) => 0,
        Err(_) => code,
    }
}

pub(super) fn execute(
    t: Target,
    mut reg: Registration,
    run: &str,
    action: Action,
) -> Result<(), String> {
    let entry = t.registered()?;
    let root = &t.root;
    reg.check(root)?;
    delete::check_registration(&entry, &reg, Some(run))?;
    if entry.slot == 0 {
        return Err(UNSAFE.into());
    }
    for name in [PLAN, COMMIT, GROW, "hyperv.sqlite", "pairing.key"] {
        catalog::check_location(&root.join(name))?;
    }
    let pending = root.join(PLAN);
    let grow = root.join(GROW);
    if !matches!(action, Action::Resize) {
        if pending.try_exists().map_err(|_| PENDING)? || grow.try_exists().map_err(|_| PENDING)? {
            return Err(PENDING.into());
        }
        let task = snapshot::parse(action)?;
        request(&t, run, false)?;
        return snapshot::from_machine(entry, task);
    }
    let plan: Plan = login::input()?;
    plan.validate(&entry.spec)?;
    let retrying = pending.try_exists().map_err(|_| PENDING)?;
    if retrying {
        if read_plan(root)? != plan {
            return Err(PENDING.into());
        }
    } else {
        save(root, PLAN, &plan)?;
    }
    if let Err(e) = request(&t, run, true) {
        if !retrying
            && matches!(
                e.as_str(),
                "uac_cancelled"
                    | "vm_hardware_unsafe"
                    | "vm_hardware_drift"
                    | "vm_hardware_inventory"
            )
        {
            let _ = fs::remove_file(&pending);
        }
        return Err(e);
    }
    if plan.after.disk_gb > plan.before.disk_gb {
        save(
            root,
            GROW,
            json!({"vm_id":t.vm_id,"disk_gb":plan.after.disk_gb}),
        )?;
    }
    let applied = Applied {
        vm_id: t.vm_id.clone(),
        run: run.to_owned(),
        plan,
    };
    save(root, COMMIT, &applied)?;
    publish(&t, run, &applied)?;
    let plan = applied.plan;
    reg.machine.as_mut().ok_or(UNSAFE)?.spec = plan.after.clone();
    let next = Uuid::new_v4().simple().to_string()[..12].to_string();
    let mark = |phase: &str| {
        save(
            root,
            STATE,
            json!({"phase":phase,"vm_id":t.vm_id,"run":next}),
        )
    };
    if grow.try_exists().map_err(|_| PENDING)? {
        let record: serde_json::Value =
            serde_json::from_slice(&fs::read(&grow).map_err(|_| PENDING)?).map_err(|_| PENDING)?;
        if record["vm_id"] != t.vm_id || record["disk_gb"] != plan.after.disk_gb {
            return Err(PENDING.into());
        }
        event("growing", json!({"disk_gb":plan.after.disk_gb}));
        let mut profile = t.profile()?.ok_or("vm_settings_required")?;
        mark("starting")?;
        let link = Link::open(root, &reg, &next, None, true).inspect_err(|e| {
            if e == "uac_cancelled" {
                let _ = mark("idle");
            }
        })?;
        let result = (|| {
            link.expect(json!(["isolated"]))?;
            login::prepare(&t, &mut profile, &link, &next)?;
            snapshot::expand_root(&t, &profile, plan.after.disk_gb)
        })();
        link.close()?;
        mark("idle")?;
        result.map_err(|_: String| "vm_filesystem_pending")?;
        fs::remove_file(grow).map_err(|_| PENDING)?;
    } else {
        mark("idle")?;
    }
    event("resized", json!({"spec":plan.after,"run":next}));
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn resizing_refuses_stale_edits_renames_and_disk_shrink() {
        let old = Spec {
            name: "Test-Guest".into(),
            cpus: 2,
            memory_gb: 4,
            dynamic_memory: None,
            disk_gb: 48,
        };
        let mut plan = Plan {
            before: old.clone(),
            gpu_p: None,
            after: Spec {
                cpus: 4,
                memory_gb: 6,
                disk_gb: 64,
                ..old.clone()
            },
        };
        assert!(plan.validate(&old).is_ok());
        assert!(plan.validate(&plan.after).is_err());
        plan.after.disk_gb = 32;
        assert_eq!(plan.validate(&old).unwrap_err(), "vm_disk_shrink");
        plan.after.disk_gb = 48;
        plan.after.name = "Other".into();
        assert!(plan.validate(&old).is_err());
    }
}

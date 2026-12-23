//! The supervisor owns the GPU adapter only between two verified offline states.
//! Recovery uses the original run and resource IDs, never an arbitrary device.
use super::{Adapter, Target, desktop, media, native::*, save};
use serde::{Deserialize, Serialize};
use std::fs;
use uuid::Uuid;
use wmi::IWbemClassWrapper as Object;

const DEVICE: &str = "Msvm_GpuPartitionSettingData";
const RESTORE: &str = "gpu-restore.json";
const ISO: &str = "gpu-boot.iso";

#[derive(Serialize, Deserialize, PartialEq, Debug)]
#[serde(deny_unknown_fields)]
struct Mapping {
    cache: bool,
    low: u64,
    high: u64,
}

impl Mapping {
    fn read(cfg: &Object) -> R<Self> {
        Ok(Self {
            cache: cfg.value("GuestControlledCacheTypes")?,
            low: cfg.value("LowMmioGapSize")?,
            high: cfg.value("HighMmioGapSize")?,
        })
    }

    fn graphics(&self) -> Self {
        Self {
            cache: true,
            low: self.low.max(1024),
            high: self.high.max(32768),
        }
    }
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Receipt {
    vm_id: Uuid,
    run: String,
    mapping: Mapping,
    device: Uuid,
}

fn firmware(h: &HyperV, vm: &Object, mapping: &Mapping) -> R<()> {
    let cfg = h.settings(vm)?;
    if cfg.value::<bool>("SecureBootEnabled")? || Mapping::read(&cfg)? != *mapping {
        ensure(vm.state()? == 3, "firmware requires power off")?;
        cfg.put_property("SecureBootEnabled", false)?;
        cfg.put_property("GuestControlledCacheTypes", mapping.cache)?;
        cfg.put_property("LowMmioGapSize", mapping.low)?;
        cfg.put_property("HighMmioGapSize", mapping.high)?;
        h.invoke(
            &h.management,
            "ModifySystemSettings",
            vec![("SystemSettings", h.xml(&cfg)?.into())],
        )?;
        let cfg = h.settings(vm)?;
        ensure(
            !cfg.value::<bool>("SecureBootEnabled")? && Mapping::read(&cfg)? == *mapping,
            "firmware mismatch",
        )?;
    }
    Ok(())
}

pub(in super::super) fn disable_secure(h: &HyperV, vm: &Object) -> R<()> {
    firmware(h, vm, &Mapping::read(&h.settings(vm)?)?)
}

fn owns(gpu: &Object, id: Uuid) -> R<()> {
    let ids = gpu.list("VirtualSystemIdentifiers")?;
    ensure(
        ids.len() == 1 && Uuid::parse_str(&ids[0])? == id,
        "unrelated GPU adapter",
    )
}

pub(in super::super) fn start(h: &HyperV, vm: &Object, t: &Target, run: &str) -> R<()> {
    ensure(
        vm.state()? == 3 && vm.id()? == Uuid::parse_str(&t.vm_id)?,
        "wrong offline VM",
    )?;
    desktop::catalog::check_location(&t.root.join(RESTORE))?;
    ensure(!t.root.join(RESTORE).try_exists()?, "pending GPU recovery")?;
    let request = t.root.join(format!("{run}.gpu"));
    desktop::catalog::check_location(&request)?;
    if !request.try_exists()? {
        return disable_secure(h, vm);
    }
    ensure(
        t.gpu_p()? && super::approved(t, &fs::read_to_string(request)?)?,
        "GPU not requested",
    )?;
    let path = t.root.join(ISO);
    desktop::catalog::check_location(&path)?;
    let image = media::gpu_marker();
    ensure(
        fs::metadata(&path)?.len() == image.len() as u64 && fs::read(&path)? == image,
        "wrong GPU marker",
    )?;
    let host = Adapter::find()?;
    let mut devices = Vec::new();
    for item in h.all("Msvm_PartitionableGpu")? {
        if host.matches(&item.string("Name")?) {
            devices.push(item);
        }
    }
    let source = one(devices)?.path()?;
    let cfg = h.settings(vm)?;
    ensure(
        h.parts(&cfg, DEVICE)?.is_empty() && h.subtype(&cfg, STORAGE, DVD)?.is_empty(),
        "unmanaged GPU or DVD",
    )?;
    let receipt = Receipt {
        vm_id: vm.id()?,
        run: run.into(),
        mapping: Mapping::read(&cfg)?,
        device: Uuid::new_v4(),
    };
    save(&t.root, RESTORE, &receipt)?;
    firmware(h, vm, &receipt.mapping.graphics())?;
    let cfg = h.settings(vm)?;
    let gpu = h.feature(DEVICE)?;
    gpu.put_property(
        "VirtualSystemIdentifiers",
        vec![receipt.device.braced().to_string()],
    )?;
    gpu.put_property("HostResource", vec![source.clone()])?;
    gpu.put_property("Reservation", 1u64)?;
    h.add(&cfg, gpu)?;
    let actual = one(h.parts(&cfg, DEVICE)?)?;
    owns(&actual, receipt.device)?;
    let resource = actual.list("HostResource")?;
    ensure(
        resource.len() == 1 && resource[0].eq_ignore_ascii_case(&source),
        "GPU not confirmed",
    )?;
    let drive = one(h.subtype(&cfg, RES, DVD_DRIVE)?)?;
    let dvd = h.template(DVD)?;
    let file = path.to_str().ok_or("invalid marker")?;
    dvd.put_property("Parent", drive.path()?)?;
    dvd.put_property("HostResource", vec![file.to_owned()])?;
    h.add(&cfg, dvd)?;
    ensure(
        one(h.subtype(&cfg, STORAGE, DVD)?)?.list("HostResource")? == [file]
            && vm_read_grant(&path, vm.id()?)?,
        "GPU marker not confirmed",
    )
}

pub(in super::super) fn restore(h: &HyperV, vm: &Object, t: &Target, run: &str) -> R<()> {
    let path = t.root.join(RESTORE);
    desktop::catalog::check_location(&path)?;
    if !path.try_exists()? {
        return Ok(());
    }
    let saved: Receipt = serde_json::from_slice(&fs::read(&path)?)?;
    ensure(
        vm.state()? == 3 && saved.vm_id == vm.id()? && saved.run == run,
        "wrong GPU receipt",
    )?;
    let cfg = h.settings(vm)?;
    let discs = h.subtype(&cfg, STORAGE, DVD)?;
    if !discs.is_empty() {
        let dvd = one(discs)?;
        ensure(
            dvd.list("HostResource")? == [t.root.join(ISO).to_str().ok_or("invalid marker")?],
            "unrelated DVD",
        )?;
        h.resources("RemoveResourceSettings", None, &[dvd])?;
    }
    let adapters = h.parts(&cfg, DEVICE)?;
    if !adapters.is_empty() {
        let gpu = one(adapters)?;
        owns(&gpu, saved.device)?;
        h.resources("RemoveResourceSettings", None, &[gpu])?;
    }
    ensure(
        h.parts(&cfg, DEVICE)?.is_empty() && h.subtype(&cfg, STORAGE, DVD)?.is_empty(),
        "GPU cleanup not confirmed",
    )?;
    firmware(h, vm, &saved.mapping)?;
    fs::remove_file(path)?;
    Ok(())
}

#[test]
fn mapping_does_not_shrink_external_reservations() {
    let original = Mapping {
        cache: false,
        low: 128,
        high: 65536,
    };
    assert_eq!(
        original.graphics(),
        Mapping {
            cache: true,
            low: 1024,
            high: 65536
        }
    );
    assert!(!original.cache);
    assert_eq!(original.low, 128);
}

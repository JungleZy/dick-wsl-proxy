//! Hyper-V reports memory quantities in MiB. Keep the mode and both bounds
//! together so that a retry can only accept a complete before or after state.
use super::{Fields, Object, R, desktop::catalog::Spec, ensure};

#[derive(Debug, Clone, Copy, Eq, PartialEq)]
pub(in super::super) struct Memory {
    startup: u64,
    bounds: Option<(u64, u64)>,
}

impl Memory {
    pub(in super::super) fn fixed(gb: u8) -> Self {
        Self {
            startup: u64::from(gb) * 1024,
            bounds: None,
        }
    }

    pub(in super::super) fn configured(spec: &Spec) -> Self {
        Self {
            bounds: spec
                .dynamic_memory
                .map(|m| (u64::from(m.min_gb) * 1024, u64::from(m.max_gb) * 1024)),
            ..Self::fixed(spec.memory_gb)
        }
    }

    pub(in super::super) fn read(ram: &Object) -> R<Self> {
        let bounds = if ram.value::<bool>("DynamicMemoryEnabled")? {
            Some((ram.value("Reservation")?, ram.value("Limit")?))
        } else {
            None
        };
        Ok(Self {
            startup: ram.value("VirtualQuantity")?,
            bounds,
        })
    }

    pub(in super::super) fn write(self, ram: &Object) -> R<()> {
        let (minimum, maximum) = self.bounds.unwrap_or((self.startup, self.startup));
        ram.put_property("VirtualQuantity", self.startup)?;
        ram.put_property("Reservation", minimum)?;
        ram.put_property("Limit", maximum)?;
        ram.put_property("DynamicMemoryEnabled", self.bounds.is_some())?;
        Ok(())
    }

    pub(in super::super) fn planned(self, before: &Spec, after: &Spec) -> R<Self> {
        let mut old = Self::configured(before);
        let mut new = Self::configured(after);
        // Legacy records only attest to the startup value. Keep external
        // limits in MiB until the user explicitly supplies managed limits.
        if before.dynamic_memory.is_none() {
            old.bounds = self.bounds;
        }
        if before.dynamic_memory.is_none() && after.dynamic_memory.is_none() {
            new.bounds = self.bounds;
            if let Some((min, max)) = self.bounds {
                ensure(
                    (min..=max).contains(&new.startup),
                    "outside dynamic memory bounds",
                )?;
            }
        }
        ensure(self == old || self == new, "memory configuration changed")?;
        Ok(new)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::controller::hyperv::desktop::catalog::DynamicMemory;

    fn spec() -> Spec {
        Spec {
            name: "Test-Guest".into(),
            cpus: 2,
            memory_gb: 4,
            dynamic_memory: Some(DynamicMemory {
                min_gb: 2,
                max_gb: 8,
            }),
            disk_gb: 32,
        }
    }

    #[test]
    fn mode_and_limit_only_edits_apply_and_replay_as_a_unit() {
        let dynamic = spec();
        let fixed = Spec {
            dynamic_memory: None,
            ..spec()
        };
        let a = Memory::fixed(4);
        let b = Memory::configured(&dynamic);
        assert_eq!(
            b,
            Memory {
                startup: 4096,
                bounds: Some((2048, 8192))
            }
        );
        for observed in [a, b] {
            assert_eq!(observed.planned(&fixed, &dynamic).unwrap(), b);
            assert_eq!(observed.planned(&dynamic, &fixed).unwrap(), a);
        }
        let mut edited = spec();
        edited.dynamic_memory.as_mut().unwrap().max_gb = 12;
        let c = Memory::configured(&edited);
        assert_eq!(b.planned(&dynamic, &edited).unwrap(), c);
        assert_eq!(c.planned(&dynamic, &edited).unwrap(), c);
        assert!(a.planned(&dynamic, &edited).is_err());
        assert!(c.planned(&dynamic, &dynamic).is_err());
        edited.memory_gb = 6;
        assert!(c.planned(&dynamic, &edited).is_err());
    }

    #[test]
    fn legacy_hyperv_limits_survive_unrelated_edits() {
        let old = Spec {
            dynamic_memory: None,
            ..spec()
        };
        let mut new = old.clone();
        let host = Memory {
            startup: 4096,
            bounds: Some((1536, 6656)),
        };
        new.cpus = 4;
        assert_eq!(host.planned(&old, &new).unwrap(), host);
        new.memory_gb = 6;
        assert_eq!(
            host.planned(&old, &new).unwrap(),
            Memory {
                startup: 6144,
                ..host
            }
        );
        new.memory_gb = 7;
        assert!(host.planned(&old, &new).is_err());
        assert_eq!(
            host.planned(&old, &spec()).unwrap(),
            Memory::configured(&spec())
        );
        assert!(host.planned(&spec(), &old).is_err());
    }

    #[test]
    #[ignore = "requires the Hyper-V WMI namespace on Windows, no VM needed"]
    fn memory_round_trips_on_an_unbound_hyperv_object() -> R<()> {
        let db = wmi::WMIConnection::with_namespace_path(r"ROOT\virtualization\v2")?;
        let ram = db.get_object("Msvm_MemorySettingData")?.spawn_instance()?;
        for memory in [
            Memory::fixed(6),
            Memory::configured(&spec()),
            Memory::fixed(4),
        ] {
            memory.write(&ram)?;
            assert_eq!(Memory::read(&ram)?, memory);
            assert_eq!(
                ram.value::<u64>("Reservation")?,
                memory.bounds.map_or(memory.startup, |b| b.0)
            );
            assert_eq!(
                ram.value::<u64>("Limit")?,
                memory.bounds.map_or(memory.startup, |b| b.1)
            );
        }
        Ok(())
    }
}

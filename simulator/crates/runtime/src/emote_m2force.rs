//! M2 force owner193090/194500 and its distinct183690/1837a0 accumulator.
//! Profile movement and observed driver variables feed the actual material
//! springs. Accumulator baselines are rebuilt each update, never fed back
//! from the last rendered frame.

use std::collections::BTreeMap;
use std::sync::Arc;

use super::{
    CpuEmoteControllerTarget, CpuM2ControllerConfig, CpuM2Material,
    CpuNative907TransitionState, EmoteError, Result,
};

#[derive(Debug)]
struct Difference {
    observed: String,
    material: String,
    power: f32,
    reciprocal_range: f32,
    construction_maximum: f32,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn cloned_force_preserves_registered_offsets_and_isolates_baseline_edits() -> Result<()> {
        let defaults = BTreeMap::from([("middle".into(), -0.0), ("last".into(), 1.25)]);
        let force = CpuM2Force::new(&CpuM2ControllerConfig::default(), &BTreeMap::new(), &defaults)?;
        let driver = BTreeMap::from([("first".into(), 3.5), ("unregistered".into(), -0.0)]);
        let mut next = force.clone();
        assert!(Arc::ptr_eq(&next.baselines, &force.baselines));
        assert_eq!(next.observed_value(&driver, "unregistered").to_bits(), (-0.0_f32).to_bits());
        assert_eq!(next.offset("middle").to_bits(), (-0.0_f32).to_bits());
        assert_eq!(next.targets()?[1].value.to_bits(), 0.0_f32.to_bits());

        next.set_baseline("first", 2.0, &driver)?;
        next.set_baseline("last", 5.0, &driver)?;
        assert_eq!(next.offset("first"), 3.5);
        assert_eq!(next.offset("last"), 1.25);
        assert_eq!(force.offset("first"), 0.0);
        assert_eq!(force.offset("last"), 1.25);
        next.prepare();
        next.add_offset("first", 1.0)?;
        let targets = next.targets()?;
        assert_eq!(targets.iter().map(|target| target.name.as_str()).collect::<Vec<_>>(), ["first", "last", "middle"]);
        assert_eq!(targets[0].value, 3.0);
        assert_eq!(targets[1].value, 5.0);

        let mut replacement = force.clone();
        replacement.inherit_overrides(&next, &driver)?;
        replacement.prepare();
        assert_eq!(replacement.offset("first"), 2.0);
        assert_eq!(replacement.offset("last"), 1.25);
        Ok(())
    }
}

#[derive(Debug, Clone)]
struct ForceBaselines {
    indices: BTreeMap<String, usize>,
    values: Vec<f32>,
    overrides: BTreeMap<String, f32>,
}

#[derive(Debug, Clone)]
pub(super) struct CpuM2Force {
    /// Aggregator+c: explicit #defval overrides, primary then secondary.
    baselines: Arc<ForceBaselines>,
    /// Aggregator+4: registered names only;1948c0 never creates a name.
    offsets: Vec<f32>,
    differences: Arc<[Difference]>,
    first_impulses: Vec<bool>,
    pub profile_position: [f32; 2],
    /// Wrapper+160: set by the actual51 position command, retained by wrapper.
    pub position_linked: bool,
}

fn finite(value: f32) -> Result<f32> {
    if value.is_finite() {
        Ok(value)
    } else {
        Err(EmoteError::InvalidResource("M2 force scalar overflow"))
    }
}

impl CpuM2Force {
    pub fn new(
        config: &CpuM2ControllerConfig,
        materials: &BTreeMap<String, CpuM2Material>,
        secondary_defaults: &BTreeMap<String, f64>,
    ) -> Result<Self> {
        let mut baselines = config.default_variables()?;
        baselines.extend(secondary_defaults.clone());
        let mut indices = BTreeMap::new();
        let mut values = Vec::with_capacity(baselines.len());
        for (name, value) in baselines {
            indices.insert(name, values.len());
            values.push(finite(value as f32)?);
        }
        let differences = config.inertia_dif.iter().map(|(observed, material, power, range)| {
            Ok(Difference {
                observed: observed.clone(),
                material: material.clone(),
                power: *power,
                reciprocal_range: finite(1.0 / *range)?,
                construction_maximum: materials.get(material).map_or(0.0, |m| m.maximum),
            })
        }).collect::<Result<Vec<_>>>()?;
        Ok(Self {
            offsets: values.clone(),
            baselines: Arc::new(ForceBaselines { indices, values, overrides: BTreeMap::new() }),
            first_impulses: vec![false; differences.len()],
            differences: differences.into(),
            profile_position: [0.0; 2],
            position_linked: false,
        })
    }

    ///183690 precedes the ordinary value/chain pass on every owner update.
    pub fn prepare(&mut self) {
        self.offsets.copy_from_slice(&self.baselines.values);
    }

    pub fn offset(&self, name: &str) -> f32 {
        self.baselines.indices.get(name).map_or(0.0, |&index| self.offsets[index])
    }

    ///183260 first writes map+c and captures virtual94 into map+4 only if
    ///absent. It does not run prepare or overwrite this update's accumulator.
    pub fn set_baseline(&mut self, name: &str, value: f32,
        driver: &BTreeMap<String, f64>) -> Result<()> {
        let value = finite(value)?;
        let current = finite(*driver.get(name).unwrap_or(&0.0) as f32)?;
        let baselines = Arc::make_mut(&mut self.baselines);
        if let Some(&index) = baselines.indices.get(name) {
            baselines.values[index] = value;
        } else {
            baselines.indices.insert(name.to_owned(), baselines.values.len());
            baselines.values.push(value);
            self.offsets.push(current);
        }
        baselines.overrides.insert(name.to_owned(), value);
        Ok(())
    }

    ///The wrapper's aggregator survives a driver replacement. New explicit
    ///#defval rows take precedence; otherwise retain its later native writes.
    pub fn inherit_overrides(&mut self, previous: &Self,
        driver: &BTreeMap<String, f64>) -> Result<()> {
        for (name, value) in &previous.baselines.overrides {
            if !self.baselines.indices.contains_key(name) {
                self.set_baseline(name, *value, driver)?;
            }
        }
        Ok(())
    }

    ///183580 adds only to a registered accumulator name.
    pub fn add_offset(&mut self, name: &str, value: f32) -> Result<()> {
        if let Some(&index) = self.baselines.indices.get(name) {
            let offset = &mut self.offsets[index];
            *offset = finite(*offset + value)?;
        }
        Ok(())
    }

    ///178570/1943d0: only differing resources in the secondary's same group.
    pub fn group_change(&mut self, config: &CpuM2ControllerConfig, from: &[u8], to: &[u8]) {
        if config.changes_within_group(from, to) {
            for (definition, first) in self.differences.iter().zip(&mut self.first_impulses) {
                if config.group_inertia.contains(&definition.observed) { *first = true; }
            }
        }
    }

    ///193400 resets histories only when the raw enable word changes.
    pub fn set_enable(&self, value: u32, transition: &mut CpuNative907TransitionState,
                      driver: &BTreeMap<String, f64>) -> Result<()> {
        if transition.enable_54 != value {
            self.seed_history(transition, driver)?;
            transition.previous_words_08_0c = transition.words_00_04;
        }
        transition.enable_54 = value;
        Ok(())
    }

    ///192b5c/192f0b seed histories from virtual94 plus the accumulator,
    ///including actual selector outputs rather than unevaluated base fields.
    pub fn seed_history(
        &self, transition: &mut CpuNative907TransitionState, driver: &BTreeMap<String, f64>,
    ) -> Result<()> {
        self.validate_observed(driver)?;
        for record in transition.group_20_24.iter_mut()
            .chain(&mut transition.group_2c_30).chain(&mut transition.group_48_4c) {
            let value = self.observed_value(driver, &record.name);
            record.from = value;
            record.to = value;
        }
        Ok(())
    }

    ///1835f0 queries the current driver and adds this update's accumulator.
    pub fn observed_value(&self, driver: &BTreeMap<String, f64>, name: &str) -> f32 {
        let value = driver.get(name).copied().unwrap_or(0.0) as f32;
        self.baselines.indices.get(name).map_or(value, |&index| value + self.offsets[index])
    }

    pub fn validate_observed(&self, driver: &BTreeMap<String, f64>) -> Result<()> {
        for (name, &index) in &self.baselines.indices {
            finite(*driver.get(name).unwrap_or(&0.0) as f32 + self.offsets[index])?;
        }
        Ok(())
    }

    ///193090: input tick0 is1, first interval is1, subsequent intervals use
    ///DWORD subtraction. No elapsed spring steps are capped or discarded.
    pub fn advance(
        &mut self,
        tick: u32,
        transition: &mut CpuNative907TransitionState,
        materials: &mut BTreeMap<String, CpuM2Material>,
        driver: &BTreeMap<String, f64>,
    ) -> Result<()> {
        let enabled = transition.enable_54 != 0;
        transition.previous_words_08_0c = if enabled {
            transition.words_00_04
        } else {
            self.profile_position.map(f32::to_bits)
        };
        transition.words_00_04 = self.profile_position.map(f32::to_bits);
        let now = tick.max(1);
        if transition.phase_58 == 0 {
            transition.phase_58 = now.wrapping_sub(1);
        }
        for (axis, records) in [
            (0, &mut transition.group_20_24),
            (1, &mut transition.group_2c_30),
        ] {
            let current = self.profile_position[axis];
            let previous = f32::from_bits(transition.previous_words_08_0c[axis]);
            for record in records {
                // Missing target materials are skipped by the original map
                // lookup, including the history writes inside that branch.
                if let Some(material) = materials.get_mut(&record.name) {
                    record.from = current;
                    record.to = if enabled { previous } else { current };
                    if enabled {
                        material.inject_impulse(current - previous)?;
                    }
                }
            }
        }
        self.validate_observed(driver)?;
        //194500 samples every observed name before injecting any impulse.
        for record in &mut transition.group_48_4c {
            record.to = record.from;
            if enabled {
                record.from = self.observed_value(driver, &record.name);
            }
        }
        for (record, (definition, first)) in transition.group_48_4c.iter_mut()
            .zip(self.differences.iter().zip(&mut self.first_impulses)) {
            if let Some(material) = materials.get_mut(&definition.material) {
                if *first {
                    //194690 resets previous, consumes44 once and omits power30.
                    record.to = record.from;
                    *first = false;
                    material.inject_impulse(definition.construction_maximum * definition.reciprocal_range)?;
                } else if record.from != record.to {
                    //1946c9..1946d9: preserve reciprocal/max/power order.
                    let impulse = ((record.from - record.to) * definition.reciprocal_range)
                        * definition.construction_maximum * definition.power;
                    material.inject_impulse(impulse)?;
                }
            }
        }
        if enabled {
            for _ in 0..now.wrapping_sub(transition.phase_58) {
                for material in materials.values_mut() {
                    material.step()?;
                }
            }
        }
        //1948c0 adds material output only to already registered variables.
        for (name, material) in materials {
            if let Some(&index) = self.baselines.indices.get(name) {
                let value = &mut self.offsets[index];
                *value = finite(*value + material.variable_offset())?;
            }
        }
        transition.phase_58 = now;
        Ok(())
    }

    ///1837a0 is after both spring and optional spline contributions.
    pub fn targets(&self) -> Result<Vec<CpuEmoteControllerTarget>> {
        self.baselines.indices.iter().map(|(name, &index)| {
            // Every registered offset has a baseline. Keep the addition to
            // positive zero, which also determines the sign of a zero target.
            Ok(CpuEmoteControllerTarget {
                name: name.clone(), value: finite(0.0 + self.offsets[index])?,
                duration: 0.0, easing: 0.0,
            })
        }).collect()
    }
}

//! Death visuals are selected by the uncapped lethal packet, never by nominal
//! weapon damage. Integer percentages keep threshold comparisons deterministic.
use super::ini_parser::IniSection;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum VehicleBreakup {
    Sections,
    Hybrid,
}

#[derive(Clone, Copy, Debug)]
pub struct OverkillRules {
    vehicle: [i64; 2],
    infantry: [i64; 2],
    deaths: [i32; 3],
    infantry_enabled: bool,
}

impl Default for OverkillRules {
    fn default() -> Self {
        Self {
            vehicle: [25, 75],
            infantry: [25, 75],
            deaths: [1, 2, 3],
            infantry_enabled: true,
        }
    }
}

impl OverkillRules {
    pub(crate) fn read(section: &IniSection) -> Self {
        let defaults = Self::default();
        let threshold = |name, fallback| {
            section
                .read_string(name, "", 64)
                .trim_end_matches('%')
                .trim()
                .parse::<i32>()
                .ok()
                .filter(|&x| x >= 0)
                .map(i64::from)
                .unwrap_or(fallback)
        };
        let pair = |a, b, base: [i64; 2]| {
            let low = threshold(a, base[0]);
            let high = threshold(b, base[1]);
            if high > low { [low, high] } else { base }
        };
        let deaths = section
            .read_list("Overkill.Infantry.Deaths", 128)
            .and_then(|list| {
                list.iter()
                    .map(|s| s.parse::<i32>())
                    .collect::<Result<Vec<_>, _>>()
                    .ok()
            })
            .and_then(|values| <[i32; 3]>::try_from(values).ok())
            .filter(|d| d.iter().all(|v| (0..=10).contains(v)))
            .unwrap_or(defaults.deaths);
        Self {
            vehicle: pair(
                "Overkill.VXL.Section",
                "Overkill.VXL.Hybrid",
                defaults.vehicle,
            ),
            infantry: pair(
                "Overkill.Infantry.Medium",
                "Overkill.Infantry.High",
                defaults.infantry,
            ),
            deaths,
            infantry_enabled: section.read_bool("Overkill.Infantry.Enabled", true),
        }
    }
    pub(crate) fn vehicle(self, percent: i64) -> Option<VehicleBreakup> {
        if percent >= self.vehicle[1] {
            Some(VehicleBreakup::Hybrid)
        } else if percent >= self.vehicle[0] {
            Some(VehicleBreakup::Sections)
        } else {
            None
        }
    }
    pub(crate) fn infantry(self, percent: i64) -> Option<i32> {
        let tier = self.infantry.iter().filter(|&&x| percent >= x).count();
        self.infantry_enabled.then_some(self.deaths[tier])
    }
}

/// Called after defenses, culling and TakeDamage decisions. A second hit on
/// an already-dead object must not start another breakup.
pub(crate) fn lethal_percent(packet: i32, remaining: i32, maximum: i32) -> Option<i64> {
    if remaining <= 0 || maximum <= 0 || packet < remaining {
        return None;
    }
    Some(100 * i64::from(packet - remaining) / i64::from(maximum))
}

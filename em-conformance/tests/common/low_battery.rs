//! The low-battery and eco settings of ZephCore 1.19.2, which EmberMesh does not have yet.

/// The keys as ZephCore writes them at their defaults (repeater and room server, right after
/// `rad_int`). No vector sets one.
const DEFAULTS: &str = ",lowbatt:0,lb_eco:3300,lb_sleep:3200,lb_resume:3600,eco:0}";

/// The oracle's `prefs.json` without these keys, adding 1 to `removed` if it had them. Every other
/// byte still has to match, so a key EmberMesh writes itself, or one that is not at its default,
/// fails.
pub fn without_low_battery_keys(oracle: &str, removed: &mut usize) -> String {
    if !oracle.contains(DEFAULTS) {
        return oracle.to_string();
    }
    *removed += 1;
    oracle.replacen(DEFAULTS, "}", 1)
}

//! xiao esp32s3 repeater: one board and role, see `fw_esp::firmware!`.
#![no_std]
#![no_main]

#[cfg(not(feature = "ext-probe"))]
fw_esp::firmware!(fw_esp::boards::XiaoEsp32s3, Repeater);

// The bench image `cargo xtask build <board> repeater --ext-probe` makes: never released.
#[cfg(feature = "ext-probe")]
fw_esp::firmware!(
    fw_esp::boards::XiaoEsp32s3,
    Repeater,
    em_app::ext_probe::ExtProbe,
    em_app::ext_probe::ExtProbe::blank()
);

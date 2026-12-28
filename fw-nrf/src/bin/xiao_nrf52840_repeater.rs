//! xiao_nrf52840, repeater role.
#![no_std]
#![no_main]

#[cfg(not(feature = "ext-probe"))]
fw_nrf::firmware!(fw_nrf::boards::xiao_nrf52840::XiaoNrf52840, Repeater);

// The bench image `cargo xtask build <board> repeater --ext-probe` makes: never released.
#[cfg(feature = "ext-probe")]
fw_nrf::firmware!(
    fw_nrf::boards::xiao_nrf52840::XiaoNrf52840,
    Repeater,
    em_app::ext_probe::ExtProbe,
    em_app::ext_probe::ExtProbe::blank()
);

//! xiao_nrf52840, repeater role with the RS-232 bridge: the `repeater` role built with feature
//! `rs232-bridge` (see `fw_nrf::firmware!`); needs `rs232-bridge`.
#![no_std]
#![no_main]

fw_nrf::firmware!(fw_nrf::boards::xiao_nrf52840::XiaoNrf52840, Repeater);

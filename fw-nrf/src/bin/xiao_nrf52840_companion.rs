//! xiao_nrf52840, companion role.
#![no_std]
#![no_main]

fw_nrf::firmware!(fw_nrf::boards::xiao_nrf52840::XiaoNrf52840, Companion);

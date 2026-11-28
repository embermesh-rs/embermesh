//! xiao_nrf54l15, companion role.
#![no_std]
#![no_main]

fw_nrf::firmware!(fw_nrf::boards::xiao_nrf54l15::XiaoNrf54l15, Companion);

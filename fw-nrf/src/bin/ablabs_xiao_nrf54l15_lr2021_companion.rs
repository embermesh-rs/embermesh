//! ablabs_xiao_nrf54l15_lr2021, companion role.
#![no_std]
#![no_main]

fw_nrf::firmware!(
    fw_nrf::boards::ablabs_xiao_nrf54l15_lr2021::AblabsXiaoNrf54l15Lr2021,
    Companion
);

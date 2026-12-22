//! elecrow_thinknode_m3, kiss role.
#![no_std]
#![no_main]

fw_nrf::firmware!(
    fw_nrf::boards::elecrow_thinknode_m3::ElecrowThinkNodeM3,
    Kiss
);

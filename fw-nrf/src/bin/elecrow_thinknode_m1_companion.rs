//! elecrow_thinknode_m1, companion role.
#![no_std]
#![no_main]

fw_nrf::firmware!(
    fw_nrf::boards::elecrow_thinknode_m1::ElecrowThinknodeM1,
    Companion
);

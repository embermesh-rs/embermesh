//! heltec_t096, repeater role.
#![no_std]
#![no_main]

fw_nrf::firmware!(fw_nrf::boards::heltec_t096::HeltecT096, Repeater);

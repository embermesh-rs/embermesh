//! rak_wismesh_tag, sensor role.
#![no_std]
#![no_main]

fw_nrf::firmware!(fw_nrf::boards::rak_wismesh_tag::RakWismeshTag, Sensor);

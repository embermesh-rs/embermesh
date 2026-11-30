//! ## Generic Access Profile
//!
//! This profile defines the generic procedures related to discovery of
//! Bluetooth devices (idle mode procedures) and link management aspects
//! of connecting to Bluetooth devices (connecting mode procedures).
//! It also defines procedures related to use of different security levels.
//! In addition, this profile includes common format requirements for
//! parameters accessible on the user interface level.

use embassy_sync::blocking_mutex::raw::RawMutex;

use crate::prelude::*;

/// The longest Device Name characteristic value (Core Spec Vol 3 Part C 12.1: 248 bytes). Upstream
/// limited it to 22, what fits an advertising packet next to the flags, but the GATT value is not
/// in the advertising data: a longer name made the server fail to build (local patch).
const DEVICE_NAME_MAX_LENGTH: usize = 248;

/// The most attributes the GAP and GATT services can add (the attribute table is sized for it).
/// With `security` and `central` the GAP service also has Central Address Resolution, between
/// Appearance and PPCP, so the handles after Appearance move: a caller that pins handles (the
/// Zephyr layout) must not build with `central` (EmberMesh asserts this count is 11).
/// GATT_SERVICE:                     1
/// └── SERVICE_CHANGED:              3 (with `PeripheralConfig::service_changed`)
/// GAP_SERVICE:                    + 1
/// ├── DEVICE_NAME:                  2
/// ├── APPEARANCE:                   2
/// ├── CENTRAL_ADDRESS_RESOLUTION:   2 (security+central only)
/// └── PREFERRED_CONN_PARAMETERS:    2 (with `PeripheralConfig::preferred_connection_parameters`)
///                                 ---
///                                 = 11 (or 13 with security+central)
#[cfg(not(feature = "security"))]
pub const GAP_SERVICE_ATTRIBUTE_COUNT: usize = 11;
/// The most attributes the GAP and GATT services can add (with security, peripheral only)
#[cfg(all(feature = "security", not(feature = "central")))]
pub const GAP_SERVICE_ATTRIBUTE_COUNT: usize = 11;
/// The most attributes the GAP and GATT services can add (with security)
#[cfg(all(feature = "security", feature = "central"))]
pub const GAP_SERVICE_ATTRIBUTE_COUNT: usize = 13;

/// Peripheral Preferred Connection Parameters (GAP characteristic 0x2A04), in the units of the
/// characteristic value.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[cfg_attr(feature = "defmt", derive(defmt::Format))]
pub struct PreferredConnectionParameters {
    /// Minimum connection interval, in units of 1.25 ms.
    pub min_interval: u16,
    /// Maximum connection interval, in units of 1.25 ms.
    pub max_interval: u16,
    /// Peripheral latency, in connection events.
    pub latency: u16,
    /// Supervision timeout, in units of 10 ms.
    pub timeout: u16,
}

impl PreferredConnectionParameters {
    /// The characteristic value: the four fields as little-endian `u16`s, in field order.
    pub fn to_le_bytes(&self) -> [u8; 8] {
        let mut out = [0; 8];
        for (chunk, v) in out
            .chunks_exact_mut(2)
            .zip([self.min_interval, self.max_interval, self.latency, self.timeout])
        {
            chunk.copy_from_slice(&v.to_le_bytes());
        }
        out
    }
}

/// Configuration for the GAP Service.
pub enum GapConfig<'a> {
    /// Peripheral device configuration.
    Peripheral(PeripheralConfig<'a>),
    /// Central device configuration.
    Central(CentralConfig<'a>),
}

/// Configuration for a peripheral device GAP Service.
pub struct PeripheralConfig<'a> {
    /// The name of the peripheral device.
    pub name: &'a str,
    /// The representation of the external appearance of the device.
    ///
    /// Example: `&appearance::sensor::GENERIC_SENSOR.`
    pub appearance: &'a BluetoothUuid16,
    /// Add the Service Changed characteristic (indicate, with a CCCD) to the GATT service, and put
    /// the GATT service first, as Zephyr does: Service Changed is then at handles 2 to 4
    /// (declaration, value, CCCD), which must not move while any client is bonded. Without it the
    /// GAP service comes first and the GATT service is empty.
    pub service_changed: bool,
    /// The write permission of the Device Name characteristic. `Some` gives it the read and write
    /// properties; a write reaches the application as a GATT write event, which must answer it with
    /// `accept_unprocessed` or `reject` (the name itself is stored read-only). `None`: read only.
    pub device_name_write: Option<PermissionLevel>,
    /// Add the Peripheral Preferred Connection Parameters characteristic (read only) after
    /// Appearance.
    pub preferred_connection_parameters: Option<PreferredConnectionParameters>,
}

/// Configuration for a central device GAP Service.
pub struct CentralConfig<'a> {
    /// The name of the central device.
    pub name: &'a str,
    /// The representation of the external appearance of the device.
    ///
    /// Example: `&appearance::sensor::GENERIC_SENSOR`
    pub appearance: &'a BluetoothUuid16,
    // TODO: Add more GAP parameters
}

impl<'a> GapConfig<'a> {
    /// Create a default peripheral configuration.
    ///
    /// This configuration will use the `UNKNOWN` appearance.
    pub fn default(name: &'a str) -> Self {
        GapConfig::Peripheral(PeripheralConfig {
            name,
            appearance: &appearance::UNKNOWN,
            service_changed: false,
            device_name_write: None,
            preferred_connection_parameters: None,
        })
    }

    /// Add the GAP config to the attribute table
    pub fn build<M: RawMutex, const MAX: usize>(
        self,
        table: &mut AttributeTable<'a, M, MAX>,
    ) -> Result<(), &'static str> {
        match self {
            GapConfig::Peripheral(config) => config.build(table),
            GapConfig::Central(config) => config.build(table),
        }
    }
}

impl<'a> PeripheralConfig<'a> {
    /// Add the peripheral GAP config to the attribute table
    fn build<M: RawMutex, const MAX: usize>(self, table: &mut AttributeTable<'a, M, MAX>) -> Result<(), &'static str> {
        // Store the name by reference (lives for `'a`); a one-shot StaticCell
        // would panic if the server is ever built twice.
        if self.name.len() > DEVICE_NAME_MAX_LENGTH {
            return Err("Device name is too long. Max length is 248 bytes");
        }

        if self.service_changed {
            // Zephyr's order: the GATT service first, so Service Changed has a fixed low handle.
            // Indicate only: the value is neither readable nor writable (Zephyr
            // `BT_GATT_PERM_NONE`), and the CCCD is open to any link, as Zephyr's.
            let mut gatt_builder = table.add_service(Service::new(service::GATT));
            gatt_builder
                .add_characteristic_small(
                    characteristic::SERVICE_CHANGED,
                    [CharacteristicProp::Indicate],
                    [0u8; 4],
                )
                .build();
            gatt_builder.build();
        }

        let mut gap_builder = table.add_service(Service::new(service::GAP));
        match self.device_name_write {
            Some(level) => {
                gap_builder
                    .add_characteristic_ro_props(
                        characteristic::DEVICE_NAME,
                        [CharacteristicProp::Read, CharacteristicProp::Write],
                        self.name,
                    )
                    .write_permission(level)
                    .build();
            }
            None => {
                gap_builder.add_characteristic_ro(characteristic::DEVICE_NAME, self.name);
            }
        }
        gap_builder.add_characteristic_ro(characteristic::APPEARANCE, self.appearance);
        #[cfg(all(feature = "security", feature = "central"))]
        gap_builder.add_characteristic_ro(characteristic::CENTRAL_ADDRESS_RESOLUTION, &1u8);
        if let Some(ppcp) = self.preferred_connection_parameters {
            gap_builder
                .add_characteristic_small(
                    characteristic::PERIPHERAL_PREFERRED_CONNECTION_PARAMETERS,
                    [CharacteristicProp::Read],
                    ppcp.to_le_bytes(),
                )
                .build();
        }
        gap_builder.build();

        if !self.service_changed {
            table.add_service(Service::new(service::GATT));
        }

        Ok(())
    }
}

impl<'a> CentralConfig<'a> {
    /// Add the peripheral GAP config to the attribute table
    fn build<M: RawMutex, const MAX: usize>(self, table: &mut AttributeTable<'a, M, MAX>) -> Result<(), &'static str> {
        // Store the name by reference (lives for `'a`); a one-shot StaticCell
        // would panic if the server is ever built twice.
        if self.name.len() > DEVICE_NAME_MAX_LENGTH {
            return Err("Device name is too long. Max length is 248 bytes");
        }

        let mut gap_builder = table.add_service(Service::new(service::GAP));
        gap_builder.add_characteristic_ro(characteristic::DEVICE_NAME, self.name);
        gap_builder.add_characteristic_ro(characteristic::APPEARANCE, self.appearance);
        #[cfg(all(feature = "security", feature = "central"))]
        gap_builder.add_characteristic_ro(characteristic::CENTRAL_ADDRESS_RESOLUTION, &1u8);
        gap_builder.build();

        table.add_service(Service::new(service::GATT));

        Ok(())
    }
}

#[cfg(test)]
mod tests {
    extern crate std;

    use embassy_sync::blocking_mutex::raw::NoopRawMutex;

    use super::*;

    // Building the GAP config twice must not panic. With the one-shot StaticCell
    // the second build panicked ("StaticCell already full").
    #[test]
    fn gap_config_can_be_built_twice() {
        for _ in 0..2 {
            let mut table: AttributeTable<'_, NoopRawMutex, 16> = AttributeTable::new();
            GapConfig::Peripheral(PeripheralConfig {
                name: "trouble",
                appearance: &appearance::UNKNOWN,
                service_changed: false,
                device_name_write: None,
                preferred_connection_parameters: None,
            })
            .build(&mut table)
            .unwrap();
        }
    }

    fn read(table: &AttributeTable<'_, NoopRawMutex, 16>, handle: u16) -> std::vec::Vec<u8> {
        let mut buf = [0u8; 32];
        let n = table.read(handle, 0, &mut buf).unwrap();
        buf[..n].to_vec()
    }

    /// A characteristic declaration: properties, value handle, 16-bit UUID.
    fn declaration(props: u8, value_handle: u16, uuid: u16) -> std::vec::Vec<u8> {
        let mut v = std::vec![props];
        v.extend(value_handle.to_le_bytes());
        v.extend(uuid.to_le_bytes());
        v
    }

    // The Zephyr layout: GATT service with Service Changed first, then GAP with a writable
    // Device Name and the Peripheral Preferred Connection Parameters.
    #[test]
    fn zephyr_layout() {
        let mut table: AttributeTable<'_, NoopRawMutex, 16> = AttributeTable::new();
        GapConfig::Peripheral(PeripheralConfig {
            name: "trouble",
            appearance: &appearance::UNKNOWN,
            service_changed: true,
            device_name_write: Some(PermissionLevel::EncryptionRequired),
            preferred_connection_parameters: Some(PreferredConnectionParameters {
                min_interval: 24,
                max_interval: 40,
                latency: 0,
                timeout: 42,
            }),
        })
        .build(&mut table)
        .unwrap();
        // Central Address Resolution (security and central) sits between Appearance and PPCP.
        let car: u16 = if cfg!(all(feature = "security", feature = "central")) { 2 } else { 0 };
        assert_eq!(table.len(), usize::from(11 + car));
        let uuids: std::vec::Vec<Uuid> = (1..=9).chain(10 + car..=11 + car).map(|h| table.uuid(h).unwrap()).collect();
        let expected: [Uuid; 11] = [
            bt_hci::uuid::declarations::PRIMARY_SERVICE.into(),
            bt_hci::uuid::declarations::CHARACTERISTIC.into(),
            characteristic::SERVICE_CHANGED.into(),
            bt_hci::uuid::descriptors::CLIENT_CHARACTERISTIC_CONFIGURATION.into(),
            bt_hci::uuid::declarations::PRIMARY_SERVICE.into(),
            bt_hci::uuid::declarations::CHARACTERISTIC.into(),
            characteristic::DEVICE_NAME.into(),
            bt_hci::uuid::declarations::CHARACTERISTIC.into(),
            characteristic::APPEARANCE.into(),
            bt_hci::uuid::declarations::CHARACTERISTIC.into(),
            characteristic::PERIPHERAL_PREFERRED_CONNECTION_PARAMETERS.into(),
        ];
        assert_eq!(uuids, expected);
        assert_eq!(read(&table, 1), [0x01, 0x18]);
        assert_eq!(read(&table, 2), declaration(0x20, 3, 0x2a05));
        assert_eq!(read(&table, 5), [0x00, 0x18]);
        assert_eq!(read(&table, 6), declaration(0x0a, 7, 0x2a00));
        assert_eq!(read(&table, 7), b"trouble");
        assert_eq!(read(&table, 8), declaration(0x02, 9, 0x2a01));
        assert_eq!(read(&table, 10 + car), declaration(0x02, 11 + car, 0x2a04));
        assert_eq!(read(&table, 11 + car), [24, 0, 40, 0, 0, 0, 42, 0]);

        let perm = |h| {
            let p = table.permissions(h).unwrap();
            (p.read, p.write)
        };
        use PermissionLevel::{Allowed, EncryptionRequired, NotAllowed};
        // Service Changed: indicate only; its CCCD open to any link.
        assert_eq!(perm(3), (NotAllowed, NotAllowed));
        assert_eq!(perm(4), (Allowed, Allowed));
        assert_eq!(perm(7), (Allowed, EncryptionRequired));
        assert_eq!(perm(9), (Allowed, NotAllowed));
        assert_eq!(perm(11 + car), (Allowed, NotAllowed));
        // The name is stored read-only: the application answers a write itself.
        assert!(table.write(7, 0, b"x").is_err());
    }

    // Without the options the layout is upstream's: GAP (name, appearance), then an empty GATT
    // service.
    #[test]
    fn default_layout_is_unchanged() {
        let mut table: AttributeTable<'_, NoopRawMutex, 16> = AttributeTable::new();
        GapConfig::default("trouble").build(&mut table).unwrap();
        let car: u16 = if cfg!(all(feature = "security", feature = "central")) { 2 } else { 0 };
        assert_eq!(table.len(), usize::from(6 + car));
        assert_eq!(read(&table, 1), [0x00, 0x18]);
        assert_eq!(read(&table, 2), declaration(0x02, 3, 0x2a00));
        assert_eq!(read(&table, 6 + car), [0x01, 0x18]);
    }
}

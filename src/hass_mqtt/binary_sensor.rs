use crate::hass_mqtt::base::{Device, EntityConfig, Origin};
use crate::hass_mqtt::instance::{publish_entity_config, EntityInstance};
use crate::service::device::Device as ServiceDevice;
use crate::service::hass::{availability_topic, topic_safe_id, HassClient};
use crate::service::state::StateHandle;
use async_trait::async_trait;
use serde::Serialize;

#[derive(Serialize, Clone, Debug)]
pub struct BinarySensorConfig {
    #[serde(flatten)]
    pub base: EntityConfig,

    pub state_topic: String,
    pub payload_on: &'static str,
    pub payload_off: &'static str,
}

impl BinarySensorConfig {
    pub async fn publish(&self, state: &StateHandle, client: &HassClient) -> anyhow::Result<()> {
        publish_entity_config("binary_sensor", state, client, &self.base, self).await
    }

    pub async fn notify_state(&self, client: &HassClient, on: bool) -> anyhow::Result<()> {
        let value = if on {
            self.payload_on
        } else {
            self.payload_off
        };
        client.publish(&self.state_topic, value).await
    }
}

/// Which flag of the kettle's `AA 17` status frame an entity shows.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum KettleFlag {
    /// Sitting on its base. The kettle pushes an IoT status frame
    /// whenever it is lifted or put back, whether or not it is heating.
    OnBase,
    /// Heating stopped because it boiled dry; clears when lifted.
    OutOfWater,
}

impl KettleFlag {
    fn id_suffix(self) -> &'static str {
        match self {
            Self::OnBase => "on-base",
            Self::OutOfWater => "out-of-water",
        }
    }

    fn name(self) -> &'static str {
        match self {
            Self::OnBase => "On Base",
            Self::OutOfWater => "Out of Water",
        }
    }

    fn device_class(self) -> Option<&'static str> {
        match self {
            Self::OnBase => None,
            Self::OutOfWater => Some("problem"),
        }
    }

    fn icon(self) -> &'static str {
        match self {
            Self::OnBase => "mdi:kettle",
            Self::OutOfWater => "mdi:water-off",
        }
    }

    fn value(self, device: &ServiceDevice) -> Option<bool> {
        match self {
            Self::OnBase => device.kettle_on_base,
            Self::OutOfWater => device.kettle_out_of_water,
        }
    }
}

/// A kettle (H7175) binary sensor decoded from its IoT status frames.
/// Unknown (nothing published) until the first frame after a restart.
pub struct KettleBinarySensor {
    sensor: BinarySensorConfig,
    flag: KettleFlag,
    device_id: String,
    state: StateHandle,
}

impl KettleBinarySensor {
    pub fn new(device: &ServiceDevice, state: &StateHandle, flag: KettleFlag) -> Self {
        let unique_id = format!(
            "binary_sensor-{id}-{suffix}",
            id = topic_safe_id(device),
            suffix = flag.id_suffix()
        );

        Self {
            sensor: BinarySensorConfig {
                base: EntityConfig {
                    availability_topic: availability_topic(),
                    name: Some(flag.name().to_string()),
                    entity_category: None,
                    origin: Origin::default(),
                    device: Device::for_device(device),
                    unique_id: unique_id.clone(),
                    device_class: flag.device_class(),
                    icon: Some(flag.icon().to_string()),
                },
                state_topic: format!("gv2mqtt/binary_sensor/{unique_id}/state"),
                payload_on: "ON",
                payload_off: "OFF",
            },
            flag,
            device_id: device.id.to_string(),
            state: state.clone(),
        }
    }
}

#[async_trait]
impl EntityInstance for KettleBinarySensor {
    async fn publish_config(&self, state: &StateHandle, client: &HassClient) -> anyhow::Result<()> {
        self.sensor.publish(state, client).await
    }

    async fn notify_state(&self, client: &HassClient) -> anyhow::Result<()> {
        let Some(device) = self.state.device_by_id(&self.device_id).await else {
            return Ok(());
        };
        match self.flag.value(&device) {
            Some(on) => self.sensor.notify_state(client, on).await,
            // Not reported yet: leave HA's state as unknown
            None => Ok(()),
        }
    }
}

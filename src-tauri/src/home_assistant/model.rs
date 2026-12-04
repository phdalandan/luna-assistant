use std::collections::{BTreeMap, HashMap};

use serde::Deserialize;
use serde_json::{Map, Value};

#[derive(Debug, Clone, Deserialize)]
pub struct FloorEntry {
    pub floor_id: String,
    pub name: String,
    #[serde(default)]
    pub aliases: Vec<Option<String>>,
}

#[derive(Debug, Clone, Deserialize)]
pub struct AreaEntry {
    pub area_id: String,
    pub name: String,
    #[serde(default)]
    pub aliases: Vec<Option<String>>,
    pub floor_id: Option<String>,
}

/// Integrations report descriptive fields loosely (a firmware of `32`), so they are read as text
/// whatever their JSON type, and one odd device never stops the registry from loading.
#[derive(Debug, Clone, Deserialize)]
pub struct DeviceEntry {
    pub id: String,
    pub area_id: Option<String>,
    #[serde(default, deserialize_with = "loose_text")]
    pub name: Option<String>,
    #[serde(default, deserialize_with = "loose_text")]
    pub name_by_user: Option<String>,
    #[serde(default, deserialize_with = "loose_text")]
    pub manufacturer: Option<String>,
    #[serde(default, deserialize_with = "loose_text")]
    pub model: Option<String>,
    #[serde(default, deserialize_with = "loose_text")]
    pub sw_version: Option<String>,
    #[serde(default, deserialize_with = "loose_text")]
    pub hw_version: Option<String>,
    /// Such as `("mac", "e8:48:b8:d6:c4:f0")`.
    #[serde(default, deserialize_with = "loose_pairs")]
    pub connections: Vec<(String, String)>,
    #[serde(default)]
    pub via_device_id: Option<String>,
}

fn text_of(value: &Value) -> Option<String> {
    match value {
        Value::String(text) => Some(text.clone()),
        Value::Number(number) => Some(number.to_string()),
        Value::Bool(flag) => Some(flag.to_string()),
        _ => None,
    }
}

fn loose_text<'de, D: serde::Deserializer<'de>>(
    deserializer: D,
) -> Result<Option<String>, D::Error> {
    Ok(text_of(&Value::deserialize(deserializer)?))
}

fn loose_pairs<'de, D: serde::Deserializer<'de>>(
    deserializer: D,
) -> Result<Vec<(String, String)>, D::Error> {
    let value = Value::deserialize(deserializer)?;
    Ok(value
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(|pair| match pair.as_array()?.as_slice() {
            [kind, value] => Some((text_of(kind)?, text_of(value)?)),
            _ => None,
        })
        .collect())
}

impl DeviceEntry {
    pub fn display_name(&self) -> Option<&str> {
        self.name_by_user.as_deref().or(self.name.as_deref())
    }
}

#[derive(Debug, Clone, Deserialize)]
pub struct EntityEntry {
    pub entity_id: String,
    pub name: Option<String>,
    pub area_id: Option<String>,
    pub device_id: Option<String>,
    #[serde(default)]
    pub aliases: Vec<Option<String>>,
    pub hidden_by: Option<String>,
    pub entity_category: Option<String>,
    /// The integration that provides the entity, such as "tplink".
    #[serde(default)]
    pub platform: Option<String>,
}

#[derive(Debug, Clone, Deserialize)]
pub struct StateEntry {
    pub entity_id: String,
    pub state: String,
    #[serde(default)]
    pub attributes: Map<String, Value>,
}

#[derive(Debug, Default)]
pub struct Registries {
    pub floors: Vec<FloorEntry>,
    pub areas: Vec<AreaEntry>,
    pub devices: Vec<DeviceEntry>,
    pub entities: Vec<EntityEntry>,
}

#[derive(Debug, Clone, PartialEq)]
pub struct Floor {
    pub id: String,
    pub name: String,
    pub aliases: Vec<String>,
}

#[derive(Debug, Clone, PartialEq)]
pub struct Area {
    pub id: String,
    pub name: String,
    pub aliases: Vec<String>,
    pub floor_id: Option<String>,
}

#[derive(Debug, Clone, PartialEq)]
pub struct Entity {
    pub id: String,
    pub name: String,
    pub aliases: Vec<String>,
    pub area_id: Option<String>,
    pub state: String,
    pub attributes: Map<String, Value>,
    /// Hidden in Home Assistant. Never offered to the model or matched by name.
    pub hidden: bool,
    /// A configuration or diagnostic entity, such as "Guest WIFI 2.4G" on a router. Found only
    /// when its own name is used.
    pub configuration: bool,
}

impl Entity {
    /// Never part of broad selections such as a whole area or every light.
    pub fn internal(&self) -> bool {
        self.hidden || self.configuration
    }

    pub fn domain(&self) -> &str {
        self.id.split_once('.').map_or("", |(domain, _)| domain)
    }

    pub fn device_class(&self) -> Option<&str> {
        self.attributes.get("device_class").and_then(Value::as_str)
    }

    pub fn supported_features(&self) -> u64 {
        self.attributes
            .get("supported_features")
            .and_then(Value::as_u64)
            .unwrap_or(0)
    }

    pub fn is_available(&self) -> bool {
        !matches!(self.state.as_str(), "unavailable" | "unknown")
    }
}

#[derive(Debug, Clone, Default)]
pub struct Home {
    pub floors: Vec<Floor>,
    pub areas: Vec<Area>,
    pub entities: BTreeMap<String, Entity>,
    entity_registry: HashMap<String, EntityEntry>,
    devices: HashMap<String, DeviceEntry>,
}

impl Home {
    pub fn build(registries: Registries, states: Vec<StateEntry>) -> Self {
        let mut home = Self {
            floors: registries
                .floors
                .into_iter()
                .map(|floor| Floor {
                    id: floor.floor_id,
                    name: floor.name,
                    aliases: flatten(floor.aliases),
                })
                .collect(),
            areas: registries
                .areas
                .into_iter()
                .map(|area| Area {
                    id: area.area_id,
                    name: area.name,
                    aliases: flatten(area.aliases),
                    floor_id: area.floor_id,
                })
                .collect(),
            entities: BTreeMap::new(),
            entity_registry: registries
                .entities
                .into_iter()
                .map(|entry| (entry.entity_id.clone(), entry))
                .collect(),
            devices: registries
                .devices
                .into_iter()
                .map(|device| (device.id.clone(), device))
                .collect(),
        };
        for state in states {
            home.apply_state(&state.entity_id.clone(), Some(state));
        }
        home
    }

    /// Applies a `state_changed` event. `None` means the entity was removed.
    pub fn apply_state(&mut self, entity_id: &str, state: Option<StateEntry>) {
        let Some(state) = state else {
            self.entities.remove(entity_id);
            return;
        };
        let entity = self.entity_from_state(state);
        self.entities.insert(entity.id.clone(), entity);
    }

    fn entity_from_state(&self, state: StateEntry) -> Entity {
        let entry = self.entity_registry.get(&state.entity_id);
        let area_id = entry.and_then(|entry| {
            entry.area_id.clone().or_else(|| {
                let device_id = entry.device_id.as_ref()?;
                self.devices.get(device_id)?.area_id.clone()
            })
        });
        let name = state
            .attributes
            .get("friendly_name")
            .and_then(Value::as_str)
            .map(str::to_owned)
            .or_else(|| entry.and_then(|entry| entry.name.clone()))
            .unwrap_or_else(|| state.entity_id.clone());
        Entity {
            name,
            aliases: entry
                .map(|entry| flatten(entry.aliases.clone()))
                .unwrap_or_default(),
            area_id,
            hidden: entry.is_some_and(|entry| entry.hidden_by.is_some()),
            configuration: entry.is_some_and(|entry| entry.entity_category.is_some()),
            id: state.entity_id,
            state: state.state,
            attributes: state.attributes,
        }
    }

    /// Marks an entity as a configuration entity in the registry, as Home Assistant does.
    #[cfg(test)]
    pub fn register_configuration(&mut self, entity_id: &str) {
        self.entity_registry.insert(
            entity_id.to_owned(),
            EntityEntry {
                entity_id: entity_id.to_owned(),
                name: None,
                area_id: None,
                device_id: None,
                aliases: Vec::new(),
                hidden_by: None,
                entity_category: Some("config".into()),
                platform: None,
            },
        );
        if let Some(entity) = self.entities.get_mut(entity_id) {
            entity.configuration = true;
        }
    }

    /// Rebuilds names, areas, and visibility from new registries, keeping current states.
    pub fn replace_registries(&mut self, registries: Registries) {
        let states = std::mem::take(&mut self.entities)
            .into_values()
            .map(|entity| StateEntry {
                entity_id: entity.id,
                state: entity.state,
                attributes: entity.attributes,
            })
            .collect();
        *self = Self::build(registries, states);
    }

    pub fn entity(&self, id: &str) -> Option<&Entity> {
        self.entities.get(id)
    }

    pub fn area(&self, id: &str) -> Option<&Area> {
        self.areas.iter().find(|area| area.id == id)
    }

    pub fn floor(&self, id: &str) -> Option<&Floor> {
        self.floors.iter().find(|floor| floor.id == id)
    }

    /// An area by ID, or by a name or alias that fits exactly one area.
    pub fn find_area(&self, reference: &str) -> Option<&Area> {
        self.area(reference).or_else(|| {
            unique(
                self.areas
                    .iter()
                    .filter(|area| named(reference, &area.name, &area.aliases)),
            )
        })
    }

    /// A floor by ID, or by a name or alias that fits exactly one floor.
    pub fn find_floor(&self, reference: &str) -> Option<&Floor> {
        self.floor(reference).or_else(|| {
            unique(
                self.floors
                    .iter()
                    .filter(|floor| named(reference, &floor.name, &floor.aliases)),
            )
        })
    }

    /// The device an entity belongs to, from the device registry.
    pub fn device_of(&self, entity_id: &str) -> Option<&DeviceEntry> {
        let device_id = self.entity_registry.get(entity_id)?.device_id.as_ref()?;
        self.devices.get(device_id)
    }

    pub fn device(&self, device_id: &str) -> Option<&DeviceEntry> {
        self.devices.get(device_id)
    }

    /// Every entity of a device, including configuration and diagnostic ones.
    pub fn entities_of_device(&self, device_id: &str) -> Vec<&Entity> {
        self.entities
            .values()
            .filter(|entity| {
                self.entity_registry
                    .get(&entity.id)
                    .is_some_and(|entry| entry.device_id.as_deref() == Some(device_id))
            })
            .collect()
    }

    /// The integration that provides an entity, such as "tplink".
    pub fn integration_of(&self, entity_id: &str) -> Option<&str> {
        self.entity_registry.get(entity_id)?.platform.as_deref()
    }

    pub fn floor_id_of(&self, entity: &Entity) -> Option<&str> {
        let area = self.area(entity.area_id.as_deref()?)?;
        area.floor_id.as_deref()
    }
}

fn named(reference: &str, name: &str, aliases: &[String]) -> bool {
    std::iter::once(name)
        .chain(aliases.iter().map(String::as_str))
        .any(|candidate| candidate.eq_ignore_ascii_case(reference.trim()))
}

fn unique<T>(mut matches: impl Iterator<Item = T>) -> Option<T> {
    let first = matches.next()?;
    matches.next().is_none().then_some(first)
}

fn flatten(aliases: Vec<Option<String>>) -> Vec<String> {
    aliases.into_iter().flatten().collect()
}

#[cfg(test)]
pub mod fixtures {
    use serde_json::json;

    use super::*;

    pub fn state(entity_id: &str, state: &str, attributes: Value) -> StateEntry {
        let mut attributes = attributes.as_object().cloned().unwrap_or_default();
        attributes
            .entry("friendly_name")
            .or_insert_with(|| json!(entity_id.split_once('.').unwrap().1.replace('_', " ")));
        StateEntry {
            entity_id: entity_id.into(),
            state: state.into(),
            attributes,
        }
    }

    fn entity_entry(
        entity_id: &str,
        area_id: Option<&str>,
        device_id: Option<&str>,
    ) -> EntityEntry {
        EntityEntry {
            entity_id: entity_id.into(),
            name: None,
            area_id: area_id.map(Into::into),
            device_id: device_id.map(Into::into),
            aliases: vec![],
            hidden_by: None,
            entity_category: None,
            platform: None,
        }
    }

    /// Two floors, five areas, and a mix of controllable and sensitive entities.
    pub fn home() -> Home {
        let (registries, states) = home_data();
        Home::build(registries, states)
    }

    /// The fixture home plus `extra` visible sensors, lights, and switches spread over its areas.
    pub fn large_home(extra: usize) -> Home {
        const AREAS: [&str; 5] = ["living_room", "kitchen", "hallway", "garage", "bedroom"];
        let (mut registries, mut states) = home_data();
        for index in 0..extra {
            let area = AREAS[index % AREAS.len()];
            let (id, value, attributes) = match index % 4 {
                0 => (
                    format!("sensor.{area}_battery_{index}"),
                    "87",
                    json!({"device_class": "battery", "unit_of_measurement": "%"}),
                ),
                1 => (
                    format!("binary_sensor.{area}_motion_{index}"),
                    "off",
                    json!({"device_class": "motion"}),
                ),
                2 => (
                    format!("light.{area}_spot_{index}"),
                    "on",
                    json!({"supported_color_modes": ["brightness"], "brightness": 200}),
                ),
                _ => (format!("switch.{area}_outlet_{index}"), "off", json!({})),
            };
            registries
                .entities
                .push(entity_entry(&id, Some(area), None));
            states.push(state(&id, value, attributes));
        }
        Home::build(registries, states)
    }

    fn home_data() -> (Registries, Vec<StateEntry>) {
        let floor = |id: &str, name: &str| FloorEntry {
            floor_id: id.into(),
            name: name.into(),
            aliases: vec![],
        };
        let area = |id: &str, name: &str, floor: &str| AreaEntry {
            area_id: id.into(),
            name: name.into(),
            aliases: vec![],
            floor_id: Some(floor.into()),
        };
        let mut hidden = entity_entry("switch.hidden_relay", Some("living_room"), None);
        hidden.hidden_by = Some("user".into());
        let mut config = entity_entry("switch.kitchen_child_lock", Some("kitchen"), None);
        config.entity_category = Some("config".into());

        let registries = Registries {
            floors: vec![
                floor("downstairs", "Downstairs"),
                floor("upstairs", "Upstairs"),
            ],
            areas: vec![
                area("living_room", "Living Room", "downstairs"),
                area("kitchen", "Kitchen", "downstairs"),
                area("hallway", "Hallway", "downstairs"),
                area("garage", "Garage", "downstairs"),
                area("bedroom", "Bedroom", "upstairs"),
            ],
            devices: vec![DeviceEntry {
                id: "lamp_device".into(),
                area_id: Some("living_room".into()),
                name: Some("Living Room Lamp".into()),
                name_by_user: None,
                manufacturer: Some("TP-Link".into()),
                model: Some("L530 Series".into()),
                sw_version: Some("1.3.1".into()),
                hw_version: Some("1.0".into()),
                connections: vec![("mac".into(), "e8:48:b8:00:00:01".into())],
                via_device_id: None,
            }],
            entities: vec![
                entity_entry("light.living_room_lamp", None, Some("lamp_device")),
                entity_entry("light.kitchen", Some("kitchen"), None),
                entity_entry("light.hallway", Some("hallway"), None),
                entity_entry("light.bedroom", Some("bedroom"), None),
                entity_entry("switch.tv_plug", Some("living_room"), None),
                entity_entry("media_player.living_room_tv", Some("living_room"), None),
                entity_entry("climate.thermostat", Some("hallway"), None),
                entity_entry("lock.front_door", Some("hallway"), None),
                entity_entry("cover.garage_door", Some("garage"), None),
                entity_entry("cover.living_room_blinds", Some("living_room"), None),
                entity_entry("sensor.bedroom_temperature", Some("bedroom"), None),
                entity_entry("scene.movie_night", None, None),
                hidden,
                config,
            ],
        };
        let states = vec![
            state(
                "light.living_room_lamp",
                "on",
                json!({"supported_color_modes": ["brightness"], "brightness": 255}),
            ),
            state(
                "light.kitchen",
                "on",
                json!({"supported_color_modes": ["onoff"]}),
            ),
            state(
                "light.hallway",
                "on",
                json!({"supported_color_modes": ["brightness"], "brightness": 128}),
            ),
            state(
                "light.bedroom",
                "off",
                json!({"supported_color_modes": ["brightness"]}),
            ),
            state("switch.tv_plug", "on", json!({})),
            state("media_player.living_room_tv", "playing", json!({})),
            state(
                "climate.thermostat",
                "heat",
                json!({"supported_features": 1, "temperature": 20, "current_temperature": 19.5, "min_temp": 7, "max_temp": 35}),
            ),
            state("lock.front_door", "locked", json!({})),
            state(
                "cover.garage_door",
                "closed",
                json!({"device_class": "garage", "supported_features": 3}),
            ),
            state(
                "cover.living_room_blinds",
                "open",
                json!({"device_class": "blind", "supported_features": 3}),
            ),
            state(
                "sensor.bedroom_temperature",
                "18.2",
                json!({"device_class": "temperature", "unit_of_measurement": "°C"}),
            ),
            state("scene.movie_night", "2026-01-01T00:00:00+00:00", json!({})),
            state("switch.hidden_relay", "on", json!({})),
            state("switch.kitchen_child_lock", "off", json!({})),
        ];
        (registries, states)
    }
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::fixtures::{home, state};
    use super::{AreaEntry, DeviceEntry, EntityEntry, Registries};

    #[test]
    fn entity_area_falls_back_to_device_area() {
        let home = home();
        let lamp = home.entity("light.living_room_lamp").unwrap();
        assert_eq!(lamp.area_id.as_deref(), Some("living_room"));
        assert_eq!(home.floor_id_of(lamp), Some("downstairs"));
    }

    #[test]
    fn hidden_and_config_entities_are_internal() {
        let home = home();
        let relay = home.entity("switch.hidden_relay").unwrap();
        assert!(relay.hidden && relay.internal());
        let child_lock = home.entity("switch.kitchen_child_lock").unwrap();
        assert!(child_lock.configuration && !child_lock.hidden && child_lock.internal());
        assert!(!home.entity("switch.tv_plug").unwrap().internal());
    }

    #[test]
    fn devices_with_numbers_or_odd_values_still_load() {
        let device: DeviceEntry = serde_json::from_value(json!({
            "id": "plug",
            "area_id": null,
            "name": "Plug",
            "sw_version": 32,
            "hw_version": null,
            "model": ["unexpected"],
            "connections": [["mac", "aa:bb"], ["zigbee", 4], ["broken"]],
        }))
        .unwrap();
        assert_eq!(device.sw_version.as_deref(), Some("32"));
        assert_eq!(device.hw_version, None);
        assert_eq!(device.model, None);
        assert_eq!(
            device.connections,
            [
                ("mac".into(), "aa:bb".into()),
                ("zigbee".into(), "4".into())
            ]
        );
    }

    #[test]
    fn state_changes_keep_registry_metadata() {
        let mut home = home();
        home.apply_state(
            "light.kitchen",
            Some(state("light.kitchen", "off", json!({}))),
        );
        let kitchen = home.entity("light.kitchen").unwrap();
        assert_eq!(kitchen.state, "off");
        assert_eq!(kitchen.area_id.as_deref(), Some("kitchen"));
    }

    #[test]
    fn replacing_registries_keeps_states_and_updates_metadata() {
        let mut home = home();
        home.apply_state(
            "light.kitchen",
            Some(state("light.kitchen", "off", json!({}))),
        );
        let mut registries = Registries {
            floors: vec![],
            areas: vec![AreaEntry {
                area_id: "kitchen".into(),
                name: "Cook Room".into(),
                aliases: vec![],
                floor_id: None,
            }],
            devices: vec![],
            entities: vec![],
        };
        registries.entities.push(EntityEntry {
            entity_id: "light.kitchen".into(),
            name: None,
            area_id: Some("kitchen".into()),
            device_id: None,
            aliases: vec!["stove light".into()].into_iter().map(Some).collect(),
            hidden_by: None,
            entity_category: None,
            platform: None,
        });
        home.replace_registries(registries);
        let kitchen = home.entity("light.kitchen").unwrap();
        assert_eq!(kitchen.state, "off");
        assert_eq!(kitchen.aliases, ["stove light"]);
        assert_eq!(home.area("kitchen").unwrap().name, "Cook Room");
        assert!(home.entity("light.bedroom").is_some());
    }

    #[test]
    fn removed_entities_are_dropped() {
        let mut home = home();
        home.apply_state("light.kitchen", None);
        assert!(home.entity("light.kitchen").is_none());
    }

    #[test]
    fn entities_without_registry_entries_have_no_area() {
        let mut home = home();
        home.apply_state(
            "light.yaml_light",
            Some(state("light.yaml_light", "on", json!({}))),
        );
        assert_eq!(home.entity("light.yaml_light").unwrap().area_id, None);
    }
}

use serde::{Deserialize, Deserializer, Serialize};

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum TitleBarItem {
    Hosts,
    Forwards,
    Credentials,
    RemoteManagement,
    QuickConnect,
    AdbDevices,
    Flashing,
    RkFlashing,
    SerialAssistant,
    TemporaryConnection,
    LocalTerminal,
    CmderTerminal,
    Theme,
}

impl TitleBarItem {
    const LEFT: &[Self] = &[
        Self::Hosts,
        Self::Forwards,
        Self::Credentials,
        Self::RemoteManagement,
    ];
    const RIGHT: &[Self] = &[
        Self::QuickConnect,
        Self::AdbDevices,
        Self::Flashing,
        Self::RkFlashing,
        Self::SerialAssistant,
        Self::TemporaryConnection,
        Self::LocalTerminal,
        Self::CmderTerminal,
        Self::Theme,
    ];

    pub(crate) fn is_left(self) -> bool {
        Self::LEFT.contains(&self)
    }

    pub(crate) fn key(self) -> &'static str {
        match self {
            Self::Hosts => "hosts",
            Self::Forwards => "forwards",
            Self::Credentials => "credentials",
            Self::RemoteManagement => "remote-management",
            Self::QuickConnect => "quick-connect",
            Self::AdbDevices => "adb-devices",
            Self::Flashing => "flashing",
            Self::RkFlashing => "rk-flashing",
            Self::SerialAssistant => "serial-assistant",
            Self::TemporaryConnection => "temporary-connection",
            Self::LocalTerminal => "local-terminal",
            Self::CmderTerminal => "cmder-terminal",
            Self::Theme => "theme",
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum TitleBarDrop {
    Before(TitleBarItem),
    After(TitleBarItem),
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct TitleBarSettings {
    left_order: Vec<TitleBarItem>,
    right_order: Vec<TitleBarItem>,
    locked: bool,
}

impl Default for TitleBarSettings {
    fn default() -> Self {
        Self {
            left_order: TitleBarItem::LEFT.to_vec(),
            right_order: TitleBarItem::RIGHT.to_vec(),
            locked: false,
        }
    }
}

impl<'de> Deserialize<'de> for TitleBarSettings {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        let value = serde_json::Value::deserialize(deserializer)?;
        let order = |key: &str, defaults: &[TitleBarItem]| {
            let mut items = Vec::with_capacity(defaults.len());
            if let Some(saved) = value[key].as_array() {
                for item in saved {
                    if let Ok(item) = TitleBarItem::deserialize(item)
                        && defaults.contains(&item)
                        && !items.contains(&item)
                    {
                        items.push(item);
                    }
                }
            }
            for &item in defaults {
                if !items.contains(&item) {
                    items.push(item);
                }
            }
            items
        };
        Ok(Self {
            left_order: order("left_order", TitleBarItem::LEFT),
            right_order: order("right_order", TitleBarItem::RIGHT),
            locked: value["locked"].as_bool().unwrap_or_default(),
        })
    }
}

impl TitleBarSettings {
    pub fn left_order(&self) -> &[TitleBarItem] {
        &self.left_order
    }

    pub fn right_order(&self) -> &[TitleBarItem] {
        &self.right_order
    }

    pub fn locked(&self) -> bool {
        self.locked
    }

    pub(crate) fn toggle_lock(&mut self) {
        self.locked = !self.locked;
    }

    pub(crate) fn is_default_order(&self) -> bool {
        self.left_order == TitleBarItem::LEFT && self.right_order == TitleBarItem::RIGHT
    }

    pub(crate) fn reset_order(&mut self) {
        self.left_order = TitleBarItem::LEFT.to_vec();
        self.right_order = TitleBarItem::RIGHT.to_vec();
    }

    pub(crate) fn move_item(&mut self, source: TitleBarItem, destination: TitleBarDrop) {
        let (target, after) = match destination {
            TitleBarDrop::Before(item) => (item, false),
            TitleBarDrop::After(item) => (item, true),
        };
        if self.locked || source == target || source.is_left() != target.is_left() {
            return;
        }
        let order = if source.is_left() {
            &mut self.left_order
        } else {
            &mut self.right_order
        };
        let from = order.iter().position(|item| *item == source).unwrap();
        let to = order.iter().position(|item| *item == target).unwrap();
        order.remove(from);
        order.insert(to + usize::from(after) - usize::from(from < to), source);
    }
}

#[cfg(test)]
mod tests {
    use super::{TitleBarDrop::*, TitleBarItem::*, TitleBarSettings};
    use crate::settings::{AppSettings, SettingsStore};

    #[test]
    fn title_bar_recovers_missing_invalid_and_duplicate_items() {
        let settings: AppSettings = serde_json::from_str(
            r#"{"host_details":true,"title_bar":{
                "left_order":["credentials","theme",null,"credentials","unknown"],
                "right_order":["theme","hosts","adb_devices",42],
                "locked":"invalid"
            }}"#,
        )
        .unwrap();
        assert!(settings.host_details);
        let layout = settings.title_bar;
        assert_eq!(
            layout.left_order(),
            [Credentials, Hosts, Forwards, RemoteManagement]
        );
        assert_eq!(
            &layout.right_order()[..3],
            [Theme, AdbDevices, QuickConnect]
        );
        assert_eq!(
            layout.right_order().len(),
            TitleBarSettings::default().right_order().len()
        );
        assert!(!layout.locked());
    }

    #[test]
    fn title_bar_order_and_lock_survive_a_restart() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("settings.json");
        let (mut store, _) = SettingsStore::load(path.clone());
        store
            .update_unnotified(|settings| {
                let layout = &mut settings.title_bar;
                layout.move_item(Hosts, After(RemoteManagement));
                layout.move_item(Flashing, Before(QuickConnect));
                layout.toggle_lock();
            })
            .unwrap()
            .unwrap();
        let (mut store, problem) = SettingsStore::load(path);
        assert!(problem.is_none());
        let layout = store.settings().title_bar;
        assert_eq!(layout.left_order().last(), Some(&Hosts));
        assert_eq!(layout.right_order()[0], Flashing);
        assert!(layout.locked());
        assert!(
            store
                .update_unnotified(|settings| {
                    settings.title_bar.move_item(Flashing, After(Theme));
                })
                .is_none()
        );
        let mut layout = layout;
        layout.reset_order();
        assert!(layout.locked());
        layout.toggle_lock();
        layout.move_item(Theme, Before(Hosts));
        layout.move_item(Theme, After(Theme));
        assert_eq!(layout, TitleBarSettings::default());
    }
}

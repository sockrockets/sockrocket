//! Desktop appearance preferences shared by startup and live reloads.
use gpui_component::ThemeMode;
use sockrocket_core::AppConfig;

pub fn theme_for(config: &AppConfig) -> ThemeMode {
    if config.theme.trim().eq_ignore_ascii_case("dark") {
        ThemeMode::Dark
    } else {
        ThemeMode::Light
    }
}

/// Only used for an external edit that changes the active theme. Compare the
/// persisted model so a simultaneous network edit still takes the full path.
pub fn only_theme_changed(mut current: AppConfig, next: &AppConfig) -> bool {
    current.theme.clone_from(&next.theme);
    // These fields describe the last session. A live snapshot reflects
    // running services instead, and neither flag is applied on reload.
    current.auto_connect = next.auto_connect;
    current.tun_was_enabled = next.tun_was_enabled;
    matches!(
        (serde_yaml::to_string(&current), serde_yaml::to_string(next)),
        (Ok(a), Ok(b)) if a == b
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn legacy_and_unknown_preferences_use_light_and_dark_round_trips() {
        let yaml = serde_yaml::to_string(&AppConfig::default()).unwrap();
        let legacy = yaml.replace("theme: light\n", "");
        let mut config = AppConfig::from_yaml_str(&legacy).unwrap();
        assert_eq!(theme_for(&config), ThemeMode::Light);
        config.theme = "unsupported".into();
        assert_eq!(theme_for(&config), ThemeMode::Light);
        config.theme = " Dark ".into();
        assert_eq!(theme_for(&config), ThemeMode::Dark);
        config.theme = theme_for(&config).name().into();
        let saved = serde_yaml::to_string(&config).unwrap();
        let reloaded = AppConfig::from_yaml_str(&saved).unwrap();
        assert_eq!(reloaded.theme, "dark");
        assert_eq!(theme_for(&reloaded), ThemeMode::Dark);
    }

    #[test]
    fn theme_change_keeps_running_services_but_does_not_mask_network_edits() {
        let mut current = AppConfig::default();
        current.health_check.enabled = true;
        let mut next = current.clone();
        next.theme = "dark".into();
        current.auto_connect = true;
        current.tun_was_enabled = true;
        assert!(only_theme_changed(current.clone(), &next));
        next.health_check.enabled = false;
        assert!(!only_theme_changed(current.clone(), &next));
        next.health_check.enabled = true;
        next.socks_port += 1;
        assert!(!only_theme_changed(current, &next));
    }
}

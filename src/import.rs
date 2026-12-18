//! Import SSH profiles from common client exports: JSON, CSV and simple
//! INI/REG/XShell XML formats. Explicit action only; nothing is imported
//! automatically and existing profiles are never overwritten silently.

use crate::config::{Profile, ProfileKind};
use std::collections::BTreeMap;

pub fn parse_import(text: &str, filename: &str) -> Result<Vec<Profile>, String> {
    let lower_name = filename.to_lowercase();
    let trimmed = text.trim_start();
    let mut profiles = Vec::new();
    if lower_name.ends_with(".json") {
        profiles = parse_json(text)?;
    } else if (trimmed.starts_with('[') || trimmed.starts_with('{'))
        && let Ok(parsed) = parse_json(text)
        && !parsed.is_empty()
    {
        profiles = parsed;
    }
    if profiles.is_empty() {
        if lower_name.ends_with(".csv") || looks_like_csv(text) {
            profiles = parse_csv(text)?;
        } else if lower_name.ends_with(".reg") || text.contains("SimonTatham\\PuTTY") {
            profiles = parse_putty_reg(text);
        } else if lower_name.ends_with(".xsh") || text.contains("<HOST>") {
            profiles = parse_xshell(text);
        } else {
            profiles = parse_ini(text);
        }
    }
    if profiles.is_empty() {
        return Err(
            "В файле не найдено ни одного SSH-профиля (нужны как минимум имя и хост).".into(),
        );
    }
    Ok(profiles)
}

fn profile_from_map(
    map: &BTreeMap<String, String>,
    fallback_name: Option<&str>,
) -> Option<Profile> {
    let host = map
        .get("host")
        .or_else(|| map.get("hostname"))
        .or_else(|| map.get("host_name"))
        .map(|value| value.trim())
        .filter(|value| !value.is_empty())?
        .to_owned();
    if host.starts_with('-') || host.chars().any(|ch| ch.is_whitespace() || ch.is_control()) {
        return None;
    }
    let name = map
        .get("name")
        .or_else(|| map.get("session"))
        .map(|value| value.trim())
        .filter(|value| !value.is_empty())
        .map(str::to_owned)
        .or_else(|| fallback_name.map(str::to_owned))
        .unwrap_or_else(|| host.clone());
    let user = map
        .get("user")
        .or_else(|| map.get("username"))
        .map(|value| value.trim())
        .filter(|value| !value.is_empty())
        .map(str::to_owned);
    let port = map
        .get("port")
        .or_else(|| map.get("portnumber"))
        .and_then(|value| value.trim().parse::<u16>().ok())
        .filter(|port| *port > 0);
    let identity = map
        .get("identity")
        .or_else(|| map.get("keyfile"))
        .or_else(|| map.get("privatekey"))
        .or_else(|| map.get("identityfile"))
        .map(|value| value.trim())
        .filter(|value| !value.is_empty())
        .map(str::to_owned);
    let group = map
        .get("group")
        .map(|value| value.trim())
        .filter(|value| !value.is_empty())
        .map(str::to_owned);
    Some(Profile {
        id: String::new(),
        name,
        kind: ProfileKind::Ssh,
        host,
        user,
        port,
        identity,
        group,
        ..Default::default()
    })
}

fn parse_json(text: &str) -> Result<Vec<Profile>, String> {
    let value: serde_json::Value =
        serde_json::from_str(text).map_err(|err| format!("Некорректный JSON: {err}"))?;
    let items = value
        .as_array()
        .cloned()
        .or_else(|| {
            value
                .get("profiles")
                .or_else(|| value.get("sessions"))
                .or_else(|| value.get("connections"))
                .and_then(|value| value.as_array())
                .cloned()
        })
        .ok_or_else(|| "Ожидался массив профилей или объект с profiles/sessions.".to_owned())?;
    let mut profiles = Vec::new();
    for item in items {
        let Some(object) = item.as_object() else {
            continue;
        };
        let mut map = BTreeMap::new();
        for (key, value) in object {
            if let Some(text) = value.as_str() {
                map.insert(key.to_lowercase(), text.to_owned());
            } else if let Some(number) = value.as_u64() {
                map.insert(key.to_lowercase(), number.to_string());
            }
        }
        if let Some(profile) = profile_from_map(&map, None) {
            profiles.push(profile);
        }
    }
    Ok(profiles)
}

fn looks_like_csv(text: &str) -> bool {
    let first = text.lines().next().unwrap_or("").to_lowercase();
    first.contains(',')
        && (first.contains("host") || first.contains("hostname"))
        && first.contains("name")
}

fn parse_csv_row(line: &str) -> Vec<String> {
    let mut fields = Vec::new();
    let mut current = String::new();
    let mut quoted = false;
    let mut chars = line.chars().peekable();
    while let Some(ch) = chars.next() {
        match ch {
            '"' if quoted && chars.peek() == Some(&'"') => {
                current.push('"');
                chars.next();
            }
            '"' => quoted = !quoted,
            ',' if !quoted => {
                fields.push(std::mem::take(&mut current));
            }
            _ => current.push(ch),
        }
    }
    fields.push(current);
    fields
}

fn parse_csv(text: &str) -> Result<Vec<Profile>, String> {
    let mut lines = text.lines().filter(|line| !line.trim().is_empty());
    let Some(header) = lines.next() else {
        return Ok(Vec::new());
    };
    let columns = parse_csv_row(header);
    let mut profiles = Vec::new();
    for line in lines {
        let fields = parse_csv_row(line);
        let mut map = BTreeMap::new();
        for (index, column) in columns.iter().enumerate() {
            if let Some(value) = fields.get(index) {
                map.insert(column.trim().to_lowercase(), value.trim().to_owned());
            }
        }
        if let Some(profile) = profile_from_map(&map, None) {
            profiles.push(profile);
        }
    }
    Ok(profiles)
}

fn parse_ini(text: &str) -> Vec<Profile> {
    let mut profiles = Vec::new();
    let mut current_name: Option<String> = None;
    let mut map: BTreeMap<String, String> = BTreeMap::new();
    let flush = |map: &mut BTreeMap<String, String>,
                 name: &mut Option<String>,
                 profiles: &mut Vec<Profile>| {
        if let Some(profile) = profile_from_map(map, name.as_deref()) {
            profiles.push(profile);
        }
        map.clear();
        *name = None;
    };
    for line in text.lines() {
        let line = line.trim();
        if line.is_empty() || line.starts_with('#') || line.starts_with(';') {
            continue;
        }
        if line.starts_with('[') && line.ends_with(']') {
            flush(&mut map, &mut current_name, &mut profiles);
            current_name = Some(line.trim_matches(['[', ']']).trim().to_owned());
            continue;
        }
        if let Some((key, value)) = line.split_once('=') {
            map.insert(
                key.trim().trim_matches('"').to_lowercase(),
                value.trim().trim_matches('"').to_owned(),
            );
        }
    }
    flush(&mut map, &mut current_name, &mut profiles);
    profiles
}

fn parse_putty_reg(text: &str) -> Vec<Profile> {
    let mut profiles = Vec::new();
    let mut current_name: Option<String> = None;
    let mut map: BTreeMap<String, String> = BTreeMap::new();
    fn flush(
        map: &mut BTreeMap<String, String>,
        name: &mut Option<String>,
        profiles: &mut Vec<Profile>,
    ) {
        if let Some(profile) = profile_from_map(map, name.as_deref()) {
            profiles.push(profile);
        }
        map.clear();
        *name = None;
    }
    for line in text.lines() {
        let trimmed = line.trim();
        if trimmed.starts_with('[') && trimmed.ends_with(']') {
            flush(&mut map, &mut current_name, &mut profiles);
            let section = trimmed.trim_matches(['[', ']']);
            let name = section
                .rsplit_once("Sessions\\")
                .map(|(_, name)| name)
                .unwrap_or(section);
            let decoded = name
                .replace("%20", " ")
                .replace("%2d", "-")
                .replace("%2D", "-");
            current_name = Some(decoded);
            continue;
        }
        if let Some((key, value)) = trimmed.split_once('=') {
            let key = key.trim().trim_matches('"').to_lowercase();
            let value = value.trim().trim_matches('"').to_owned();
            if key == "portnumber" {
                if let Some(hex) = value.strip_prefix("dword:")
                    && let Ok(parsed) = u32::from_str_radix(hex, 16)
                {
                    map.insert("port".into(), parsed.to_string());
                }
            } else {
                map.insert(key, value);
            }
        }
    }
    flush(&mut map, &mut current_name, &mut profiles);
    profiles
}

fn parse_xshell(text: &str) -> Vec<Profile> {
    let get = |tag: &str| -> Option<String> {
        let start = text.find(&format!("<{tag}>"))? + tag.len() + 2;
        let end = text[start..].find(&format!("</{tag}>"))? + start;
        Some(text[start..end].trim().to_owned())
    };
    let host = get("HOST").or_else(|| get("Host")).unwrap_or_default();
    if host.is_empty() {
        return Vec::new();
    }
    let name = get("NAME").or_else(|| get("Name"));
    let user = get("USERNAME").or_else(|| get("UserName"));
    let port = get("PORT").or_else(|| get("Port"));
    let mut map = BTreeMap::new();
    map.insert("host".into(), host);
    if let Some(user) = user {
        map.insert("user".into(), user);
    }
    if let Some(port) = port {
        map.insert("port".into(), port);
    }
    profile_from_map(&map, name.as_deref())
        .into_iter()
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_json_profiles() {
        let text = r#"[{"name":"prod","host":"prod.example.invalid","user":"root","port":2222,"group":"production"}]"#;
        let profiles = parse_import(text, "profiles.json").unwrap();
        assert_eq!(profiles.len(), 1);
        assert_eq!(profiles[0].host, "prod.example.invalid");
        assert_eq!(profiles[0].port, Some(2222));
        assert_eq!(profiles[0].group.as_deref(), Some("production"));
    }

    #[test]
    fn parses_csv_profiles() {
        let text = "name,host,user,port,group\nprod,prod.example.invalid,root,22,production\n";
        let profiles = parse_import(text, "profiles.csv").unwrap();
        assert_eq!(profiles.len(), 1);
        assert_eq!(profiles[0].name, "prod");
        assert_eq!(profiles[0].user.as_deref(), Some("root"));
    }

    #[test]
    fn parses_putty_registry_export() {
        let text = r#"[HKEY_CURRENT_USER\Software\SimonTatham\PuTTY\Sessions\prod%20web]
"HostName"="prod.example.invalid"
"UserName"="deploy"
"PortNumber"=dword:00000016
"#;
        let profiles = parse_import(text, "putty.reg").unwrap();
        assert_eq!(profiles.len(), 1);
        assert_eq!(profiles[0].name, "prod web");
        assert_eq!(profiles[0].host, "prod.example.invalid");
        assert_eq!(profiles[0].port, Some(22));
        assert_eq!(profiles[0].user.as_deref(), Some("deploy"));
    }

    #[test]
    fn parses_xshell_xml() {
        let text = "<Session><NAME>stage</NAME><HOST>stage.example.invalid</HOST><PORT>2200</PORT><USERNAME>qa</USERNAME></Session>";
        let profiles = parse_import(text, "stage.xsh").unwrap();
        assert_eq!(profiles.len(), 1);
        assert_eq!(profiles[0].name, "stage");
        assert_eq!(profiles[0].port, Some(2200));
    }

    #[test]
    fn parses_generic_ini_sections() {
        let text = "[prod]\nHostName=prod.example.invalid\nUserName=root\nPort=2222\n\n[stage]\nHostName=stage.example.invalid\n";
        let profiles = parse_import(text, "mobaxterm.ini").unwrap();
        assert_eq!(profiles.len(), 2);
        assert_eq!(profiles[0].name, "prod");
        assert_eq!(profiles[1].name, "stage");
    }
}

//! Who may do what to this device. Incoming streams fall into five access
//! groups, ordered by risk; each member gets a rule per group, decided by
//! this device alone. The rules live in the device's own state directory
//! (`access.json`, sealed when a storage key is set) and never in the
//! group state or adverts, so no other member learns who is trusted.
//!
//! Above the groups, a member can be blocked: it gets nothing, whatever
//! its rules say, and keeps them for when it is unblocked. Below the
//! services group, each saved service has a rule of its own (everyone,
//! chosen devices or nobody); a member needs both.

use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};

use nostr::prelude::PublicKey;
use serde::{Deserialize, Serialize};

const FILE: &str = "access.json";

/// What an incoming stream asks to do.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Group {
    /// Send me things: files, chat, clipboard.
    Send,
    /// Use my services: forwards to the default service and served ports.
    Services,
    /// Control this device: terminal.
    Control,
    /// See this device's screen.
    Screen,
    /// Act on the screen it sees (needs `Screen` too).
    #[serde(rename = "screen-control")]
    ScreenControl,
}

impl Group {
    pub const ALL: [Group; 5] = [
        Group::Send,
        Group::Services,
        Group::Control,
        Group::Screen,
        Group::ScreenControl,
    ];

    /// The name used in the CLI and settings (`send`, `services`,
    /// `control`, `screen`, `screen-control`).
    #[must_use]
    pub fn name(self) -> &'static str {
        match self {
            Group::Send => "send",
            Group::Services => "services",
            Group::Control => "control",
            Group::Screen => "screen",
            Group::ScreenControl => "screen-control",
        }
    }

    /// The inverse of [`Group::name`].
    #[must_use]
    pub fn parse(s: &str) -> Option<Group> {
        Group::ALL
            .into_iter()
            .find(|g| g.name().eq_ignore_ascii_case(s.trim()))
    }

    /// Whether a rule may be [`Rule::Ask`]: not where asking would hold up
    /// every message or connection.
    #[must_use]
    pub fn can_ask(self) -> bool {
        !matches!(self, Group::Send | Group::Services)
    }

    /// The groups 0.12.0 added.
    fn is_screen(self) -> bool {
        matches!(self, Group::Screen | Group::ScreenControl)
    }

    /// Today's behavior for the first two groups; the others ask.
    #[must_use]
    pub fn default_rule(self) -> Rule {
        match self {
            Group::Send | Group::Services => Rule::Allow,
            Group::Control | Group::Screen | Group::ScreenControl => Rule::Ask,
        }
    }
}

/// A member's rule for one group.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Rule {
    Allow,
    Deny,
    /// Ask on first use ([`Group::can_ask`]): the host decides each
    /// request.
    Ask,
}

impl Rule {
    #[must_use]
    pub fn name(self) -> &'static str {
        match self {
            Rule::Allow => "allow",
            Rule::Deny => "deny",
            Rule::Ask => "ask",
        }
    }
}

#[derive(Debug, thiserror::Error)]
pub enum AccessError {
    #[error("only control, screen and screen-control can be set to ask")]
    AskOutsideControl,
    /// A device added later would see the screen without anyone deciding so.
    #[error("the screen can be allowed to chosen devices only, not to everyone")]
    ScreenForEveryone,
    #[error("access settings: {0}")]
    Io(#[from] std::io::Error),
}

#[derive(Debug, Default, Clone, Serialize, Deserialize, PartialEq, Eq)]
struct Rules(BTreeMap<Group, Rule>);

/// Who may use one service, among the members the services group allows.
/// A service without a rule of its own is for everyone: that is how every
/// service behaved before services had rules, so updating changes nothing.
#[derive(Debug, Default, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "rule", rename_all = "lowercase")]
pub enum ServiceRule {
    #[default]
    Everyone,
    /// These members (hex public keys), and no other.
    Chosen {
        #[serde(default)]
        devices: BTreeSet<String>,
    },
    Nobody,
}

impl ServiceRule {
    /// Chosen devices, from public keys.
    #[must_use]
    pub fn chosen<'a>(devices: impl IntoIterator<Item = &'a PublicKey>) -> Self {
        ServiceRule::Chosen {
            devices: devices.into_iter().map(PublicKey::to_hex).collect(),
        }
    }

    /// Whether the rule lets `device` in.
    #[must_use]
    pub fn admits(&self, device: &PublicKey) -> bool {
        match self {
            ServiceRule::Everyone => true,
            ServiceRule::Chosen { devices } => devices.contains(&device.to_hex()),
            ServiceRule::Nobody => false,
        }
    }

    /// The chosen members (none for everyone and nobody).
    #[must_use]
    pub fn devices(&self) -> Vec<PublicKey> {
        match self {
            ServiceRule::Chosen { devices } => devices
                .iter()
                .filter_map(|k| PublicKey::from_hex(k).ok())
                .collect(),
            _ => Vec::new(),
        }
    }

    /// The name used in the CLI (`everyone`, `chosen`, `nobody`).
    #[must_use]
    pub fn name(&self) -> &'static str {
        match self {
            ServiceRule::Everyone => "everyone",
            ServiceRule::Chosen { .. } => "chosen",
            ServiceRule::Nobody => "nobody",
        }
    }
}

#[derive(Debug, Default, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(from = "Stored", into = "Stored")]
struct Settings {
    /// Rules for every member without one of its own.
    defaults: Rules,
    /// Per member (hex public key).
    devices: BTreeMap<String, Rules>,
    /// Members refused everything (hex public keys). Their rules stay.
    blocked: BTreeSet<String>,
    /// Per saved service, by name; a service without one is for everyone.
    services: BTreeMap<String, ServiceRule>,
}

/// The settings as the file has them. The groups 0.12.0 added are apart:
/// an older version cannot read a file that names a group it does not
/// know, and would not start; a field it does not know it skips. Going
/// back to one then drops these rules, and the screen asks again.
#[derive(Default, Serialize, Deserialize)]
struct Stored {
    #[serde(default)]
    defaults: Rules,
    #[serde(default)]
    devices: BTreeMap<String, Rules>,
    #[serde(default, skip_serializing_if = "BTreeSet::is_empty")]
    blocked: BTreeSet<String>,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    services: BTreeMap<String, ServiceRule>,
    #[serde(default, skip_serializing_if = "Rules::is_empty")]
    screen_defaults: Rules,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    screen_devices: BTreeMap<String, Rules>,
}

impl Rules {
    fn is_empty(&self) -> bool {
        self.0.is_empty()
    }

    /// Take out the rules of the groups 0.12.0 added.
    fn split_screen(&mut self) -> Rules {
        let out = self.0.iter().filter(|(g, _)| g.is_screen());
        let out = Rules(out.map(|(g, r)| (*g, *r)).collect());
        self.0.retain(|g, _| !g.is_screen());
        out
    }
}

impl From<Settings> for Stored {
    fn from(mut s: Settings) -> Self {
        let screen_defaults = s.defaults.split_screen();
        let screen_devices = s
            .devices
            .iter_mut()
            .map(|(d, r)| (d.clone(), r.split_screen()))
            .filter(|(_, r)| !r.is_empty())
            .collect();
        s.devices.retain(|_, r| !r.is_empty());
        Self {
            defaults: s.defaults,
            devices: s.devices,
            blocked: s.blocked,
            services: s.services,
            screen_defaults,
            screen_devices,
        }
    }
}

impl From<Stored> for Settings {
    fn from(s: Stored) -> Self {
        let (mut defaults, mut devices) = (s.defaults, s.devices);
        defaults.0.extend(s.screen_defaults.0);
        for (d, r) in s.screen_devices {
            devices.entry(d).or_default().0.extend(r.0);
        }
        Self {
            defaults,
            devices,
            blocked: s.blocked,
            services: s.services,
        }
    }
}

/// The rules, loaded from and saved to a state directory.
#[derive(Debug, Clone)]
pub struct Access {
    path: Option<PathBuf>,
    settings: Settings,
}

impl Access {
    /// Load `dir/access.json`; missing means every default. An unreadable
    /// file is an error rather than a silent reset to the defaults, which
    /// could allow what the owner denied.
    pub fn load(dir: &Path) -> Result<Self, AccessError> {
        let path = dir.join(FILE);
        let settings = crate::fsutil::read_json(&path)?.unwrap_or_default();
        Ok(Self {
            path: Some(path),
            settings,
        })
    }

    /// Rules kept in memory only (tests, a client without a directory).
    #[must_use]
    pub fn in_memory() -> Self {
        Self {
            path: None,
            settings: Settings::default(),
        }
    }

    /// The rule for every member without one of its own.
    #[must_use]
    pub fn default_rule(&self, group: Group) -> Rule {
        self.settings
            .defaults
            .0
            .get(&group)
            .copied()
            .unwrap_or_else(|| group.default_rule())
    }

    /// The rule that applies to `device` for `group`: deny while it is
    /// blocked, else its own rule, else the default.
    #[must_use]
    pub fn rule(&self, device: &PublicKey, group: Group) -> Rule {
        if self.is_blocked(device) {
            return Rule::Deny;
        }
        self.own_rule(device, group)
            .unwrap_or_else(|| self.default_rule(group))
    }

    /// Whether `device` is blocked.
    #[must_use]
    pub fn is_blocked(&self, device: &PublicKey) -> bool {
        self.settings.blocked.contains(&device.to_hex())
    }

    /// The blocked members.
    #[must_use]
    pub fn blocked(&self) -> Vec<PublicKey> {
        self.settings
            .blocked
            .iter()
            .filter_map(|k| PublicKey::from_hex(k).ok())
            .collect()
    }

    /// Block or unblock `device` and save. Its rules are kept either way.
    pub fn set_blocked(&mut self, device: &PublicKey, blocked: bool) -> Result<(), AccessError> {
        let mut next = self.settings.clone();
        if blocked {
            next.blocked.insert(device.to_hex());
        } else {
            next.blocked.remove(&device.to_hex());
        }
        self.save(next)
    }

    /// The rule of the service called `name` (everyone when it has none).
    #[must_use]
    pub fn service_rule(&self, name: &str) -> ServiceRule {
        self.settings
            .services
            .get(name)
            .cloned()
            .unwrap_or_default()
    }

    /// Set the rule of the service called `name` and save. Everyone is
    /// stored as no rule, the same thing.
    pub fn set_service_rule(&mut self, name: &str, rule: ServiceRule) -> Result<(), AccessError> {
        let mut next = self.settings.clone();
        if rule == ServiceRule::Everyone {
            next.services.remove(name);
        } else {
            next.services.insert(name.to_string(), rule);
        }
        self.save(next)
    }

    /// Drop the rule of a service that was removed, so a later service
    /// with the same name starts without it.
    pub fn forget_service(&mut self, name: &str) -> Result<(), AccessError> {
        let mut next = self.settings.clone();
        next.services.remove(name);
        self.save(next)
    }

    /// The rule that applies to `device` using a service: the services
    /// group's (deny while blocked; ask is never set for services), then,
    /// for a saved service (`Some(name)`), that service's own rule. A
    /// quick expose or the default service (`None`) has no rule of its own.
    #[must_use]
    pub fn service_access(&self, device: &PublicKey, service: Option<&str>) -> Rule {
        let group = self.rule(device, Group::Services);
        if group != Rule::Allow {
            return group;
        }
        match service {
            Some(name) if !self.service_rule(name).admits(device) => Rule::Deny,
            _ => Rule::Allow,
        }
    }

    /// `device`'s own rule for `group`, if it has one.
    #[must_use]
    pub fn own_rule(&self, device: &PublicKey, group: Group) -> Option<Rule> {
        self.settings
            .devices
            .get(&device.to_hex())
            .and_then(|r| r.0.get(&group).copied())
    }

    /// Members with a rule of their own.
    #[must_use]
    pub fn devices(&self) -> Vec<PublicKey> {
        self.settings
            .devices
            .keys()
            .filter_map(|k| PublicKey::from_hex(k).ok())
            .collect()
    }

    /// Set `device`'s rule for `group` (`None` device: the default for
    /// everyone; `None` rule: back to the default) and save.
    pub fn set(
        &mut self,
        device: Option<&PublicKey>,
        group: Group,
        rule: Option<Rule>,
    ) -> Result<(), AccessError> {
        if rule == Some(Rule::Ask) && !group.can_ask() {
            return Err(AccessError::AskOutsideControl);
        }
        if device.is_none() && rule == Some(Rule::Allow) && group.is_screen() {
            return Err(AccessError::ScreenForEveryone);
        }
        let mut next = self.settings.clone();
        match device {
            None => match rule {
                Some(r) if r != group.default_rule() => {
                    next.defaults.0.insert(group, r);
                }
                _ => {
                    next.defaults.0.remove(&group);
                }
            },
            Some(d) => {
                let key = d.to_hex();
                let rules = next.devices.entry(key.clone()).or_default();
                match rule {
                    Some(r) => {
                        rules.0.insert(group, r);
                    }
                    None => {
                        rules.0.remove(&group);
                    }
                }
                if rules.0.is_empty() {
                    next.devices.remove(&key);
                }
            }
        }
        self.save(next)
    }

    /// Drop every rule of `device`'s own and save.
    pub fn reset(&mut self, device: &PublicKey) -> Result<(), AccessError> {
        let mut next = self.settings.clone();
        next.devices.remove(&device.to_hex());
        self.save(next)
    }

    /// Drop the allow rules of `devices` (members that were removed from
    /// the mesh) and save. Their blocks and asks stay: dropping those could
    /// let the device back in through a looser default. A device added
    /// back with the same key so starts from the defaults, never from an
    /// old allow. Being chosen for a service is an allow too, and goes.
    /// Returns the devices that lost a rule.
    pub fn forget_allows(&mut self, devices: &[PublicKey]) -> Result<Vec<PublicKey>, AccessError> {
        let mut next = self.settings.clone();
        let mut dropped = Vec::new();
        for d in devices {
            let key = d.to_hex();
            let mut lost = false;
            for rule in next.services.values_mut() {
                if let ServiceRule::Chosen { devices } = rule {
                    lost |= devices.remove(&key);
                }
            }
            if let Some(rules) = next.devices.get_mut(&key) {
                let before = rules.0.len();
                rules.0.retain(|_, r| *r != Rule::Allow);
                lost |= rules.0.len() != before;
                if rules.0.is_empty() {
                    next.devices.remove(&key);
                }
            }
            if lost {
                dropped.push(*d);
            }
        }
        self.save(next)?;
        Ok(dropped)
    }

    fn save(&mut self, next: Settings) -> Result<(), AccessError> {
        if next == self.settings {
            return Ok(());
        }
        if let Some(path) = &self.path {
            let json = serde_json::to_vec_pretty(&next).map_err(std::io::Error::other)?;
            crate::fsutil::write_secret(path, &json)?;
        }
        self.settings = next;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn pk() -> PublicKey {
        crate::Identity::generate().public_key()
    }

    #[test]
    fn defaults_keep_todays_behavior_and_control_asks() {
        let a = Access::in_memory();
        let d = pk();
        assert_eq!(a.rule(&d, Group::Send), Rule::Allow);
        assert_eq!(a.rule(&d, Group::Services), Rule::Allow);
        assert_eq!(a.rule(&d, Group::Control), Rule::Ask);
    }

    /// 0.11 must still read the file (see [`Stored`]), and no rule for the
    /// terminal opens the screen.
    #[test]
    fn screen_rules_are_their_own_and_kept_where_older_versions_skip_them() {
        #[derive(Deserialize, PartialEq, Eq, PartialOrd, Ord)]
        #[serde(rename_all = "lowercase")]
        enum OldGroup {
            Send,
            Services,
            Control,
        }
        #[derive(Deserialize)]
        struct Old {
            defaults: BTreeMap<OldGroup, Rule>,
            devices: BTreeMap<String, BTreeMap<OldGroup, Rule>>,
        }
        let dir = std::env::temp_dir().join(format!("noscat-access-screen-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let (d, e) = (pk(), pk());
        let mut a = Access::load(&dir).unwrap();
        a.set(Some(&d), Group::Control, Some(Rule::Allow)).unwrap();
        assert_eq!(a.rule(&d, Group::Screen), Rule::Ask);
        a.set(Some(&d), Group::Screen, Some(Rule::Allow)).unwrap();
        assert_eq!(a.rule(&d, Group::ScreenControl), Rule::Ask);
        a.set(Some(&e), Group::Screen, Some(Rule::Deny)).unwrap();
        a.set(None, Group::ScreenControl, Some(Rule::Deny)).unwrap();

        for g in [Group::Screen, Group::ScreenControl] {
            assert!(matches!(
                a.set(None, g, Some(Rule::Allow)),
                Err(AccessError::ScreenForEveryone)
            ));
        }

        let back = Access::load(&dir).unwrap();
        assert_eq!(back.settings, a.settings);
        let old: Old = crate::fsutil::read_json(&dir.join(FILE)).unwrap().unwrap();
        assert!(old.defaults.is_empty());
        assert_eq!(old.devices.len(), 1, "only the terminal's rule");

        a.forget_allows(&[d, e]).unwrap();
        assert_eq!(a.rule(&d, Group::Screen), Rule::Ask);
        assert_eq!(a.rule(&e, Group::Screen), Rule::Deny);
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn a_members_rule_beats_the_default_and_ask_is_control_only() {
        let mut a = Access::in_memory();
        let (d, e) = (pk(), pk());
        a.set(None, Group::Send, Some(Rule::Deny)).unwrap();
        a.set(Some(&d), Group::Send, Some(Rule::Allow)).unwrap();
        assert_eq!(a.rule(&d, Group::Send), Rule::Allow);
        assert_eq!(a.rule(&e, Group::Send), Rule::Deny);
        assert!(matches!(
            a.set(Some(&d), Group::Services, Some(Rule::Ask)),
            Err(AccessError::AskOutsideControl)
        ));
        a.set(Some(&d), Group::Send, None).unwrap();
        assert_eq!(a.rule(&d, Group::Send), Rule::Deny);
        assert!(
            a.devices().is_empty(),
            "a member with no rules left is dropped"
        );
    }

    #[test]
    fn a_departed_member_loses_its_allows_and_keeps_its_blocks_and_asks() {
        let mut a = Access::in_memory();
        let (stays, gone, blocked, unknown) = (pk(), pk(), pk(), pk());
        a.set(None, Group::Control, Some(Rule::Allow)).unwrap();
        a.set(Some(&stays), Group::Control, Some(Rule::Allow))
            .unwrap();
        a.set(Some(&gone), Group::Control, Some(Rule::Allow))
            .unwrap();
        a.set(Some(&gone), Group::Send, Some(Rule::Deny)).unwrap();
        a.set(Some(&blocked), Group::Control, Some(Rule::Ask))
            .unwrap();
        a.set(Some(&blocked), Group::Services, Some(Rule::Allow))
            .unwrap();
        let dropped = a.forget_allows(&[gone, blocked, unknown]).unwrap();
        assert_eq!(dropped, vec![gone, blocked]);
        assert_eq!(
            a.own_rule(&stays, Group::Control),
            Some(Rule::Allow),
            "a member keeps its rules"
        );
        assert_eq!(a.own_rule(&gone, Group::Control), None, "an allow goes");
        assert_eq!(a.rule(&gone, Group::Send), Rule::Deny, "a block stays");
        assert_eq!(a.own_rule(&blocked, Group::Services), None);
        assert_eq!(
            a.rule(&blocked, Group::Control),
            Rule::Ask,
            "an ask stays, though the default allows"
        );
        assert!(
            a.forget_allows(&[gone, blocked]).unwrap().is_empty(),
            "nothing left to drop"
        );
    }

    #[test]
    fn a_blocked_member_gets_nothing_and_keeps_its_rules() {
        let mut a = Access::in_memory();
        let d = pk();
        a.set(Some(&d), Group::Control, Some(Rule::Allow)).unwrap();
        a.set_blocked(&d, true).unwrap();
        assert!(a.is_blocked(&d));
        for g in Group::ALL {
            assert_eq!(a.rule(&d, g), Rule::Deny, "{g:?}");
        }
        assert_eq!(a.service_access(&d, None), Rule::Deny);
        assert_eq!(
            a.own_rule(&d, Group::Control),
            Some(Rule::Allow),
            "its rules stay"
        );
        assert_eq!(a.blocked(), vec![d]);
        a.set_blocked(&d, false).unwrap();
        assert_eq!(
            a.rule(&d, Group::Control),
            Rule::Allow,
            "unblocking restores them"
        );
    }

    #[test]
    fn a_service_needs_the_services_group_and_its_own_rule() {
        let mut a = Access::in_memory();
        let (chosen, other, kept_out) = (pk(), pk(), pk());
        assert_eq!(
            a.service_access(&other, Some("grafana")),
            Rule::Allow,
            "no rule of its own is everyone"
        );
        a.set_service_rule("grafana", ServiceRule::chosen([&chosen, &kept_out]))
            .unwrap();
        a.set_service_rule("db", ServiceRule::Nobody).unwrap();
        a.set(Some(&kept_out), Group::Services, Some(Rule::Deny))
            .unwrap();
        assert_eq!(a.service_access(&chosen, Some("grafana")), Rule::Allow);
        assert_eq!(a.service_access(&other, Some("grafana")), Rule::Deny);
        assert_eq!(
            a.service_access(&kept_out, Some("grafana")),
            Rule::Deny,
            "the services group comes first"
        );
        assert_eq!(a.service_access(&chosen, Some("db")), Rule::Deny);
        assert_eq!(
            a.service_access(&chosen, None),
            Rule::Allow,
            "a quick expose has no rule of its own"
        );
        assert_eq!(a.service_access(&kept_out, None), Rule::Deny);
        a.forget_service("grafana").unwrap();
        assert_eq!(
            a.service_rule("grafana"),
            ServiceRule::Everyone,
            "a reused name starts without the old rule"
        );
        a.set_service_rule("db", ServiceRule::Everyone).unwrap();
        assert!(
            a.settings.services.is_empty(),
            "everyone is stored as no rule"
        );
    }

    #[test]
    fn a_departed_member_is_no_longer_chosen() {
        let mut a = Access::in_memory();
        let (stays, gone) = (pk(), pk());
        a.set_service_rule("grafana", ServiceRule::chosen([&stays, &gone]))
            .unwrap();
        assert_eq!(a.forget_allows(&[gone]).unwrap(), vec![gone]);
        assert_eq!(a.service_rule("grafana").devices(), vec![stays]);
    }

    #[test]
    fn a_file_from_before_service_rules_loads_as_it_behaved() {
        let dir = std::env::temp_dir().join(format!("noscat-access-old-{}", rand::random::<u32>()));
        std::fs::create_dir_all(&dir).unwrap();
        let d = pk();
        let old = format!(
            r#"{{"defaults":{{"services":"deny"}},"devices":{{"{}":{{"services":"allow"}}}}}}"#,
            d.to_hex()
        );
        std::fs::write(dir.join(FILE), old).unwrap();
        let a = Access::load(&dir).unwrap();
        assert_eq!(a.service_access(&d, Some("grafana")), Rule::Allow);
        assert_eq!(a.service_access(&pk(), Some("grafana")), Rule::Deny);
        assert!(!a.is_blocked(&d));
        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn rules_survive_a_restart_and_a_bad_file_is_an_error() {
        let dir = std::env::temp_dir().join(format!("noscat-access-{}", rand::random::<u32>()));
        std::fs::create_dir_all(&dir).unwrap();
        let d = pk();
        let mut a = Access::load(&dir).unwrap();
        a.set(Some(&d), Group::Control, Some(Rule::Allow)).unwrap();
        a.set(None, Group::Services, Some(Rule::Deny)).unwrap();
        a.set_blocked(&d, true).unwrap();
        a.set_service_rule("db", ServiceRule::chosen([&d])).unwrap();
        a.set_blocked(&d, false).unwrap();
        let b = Access::load(&dir).unwrap();
        assert_eq!(b.service_rule("db"), ServiceRule::chosen([&d]));
        assert_eq!(b.rule(&d, Group::Control), Rule::Allow);
        assert_eq!(b.default_rule(Group::Services), Rule::Deny);
        assert_eq!(b.devices(), vec![d]);
        std::fs::write(dir.join(FILE), b"{not json").unwrap();
        assert!(Access::load(&dir).is_err());
        std::fs::remove_dir_all(&dir).ok();
    }
}

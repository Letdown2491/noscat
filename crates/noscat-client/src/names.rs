//! Who learns the name of a service (0.12.0). The advert goes to every
//! member, so it names only services every member may use; the others are
//! told to each member that may use them, on its own connection.

use std::collections::HashMap;

use noscat_core::access::{Access, Group, Rule, ServiceRule};
use noscat_core::services::Service;
use nostr::prelude::PublicKey;

/// What goes where.
#[derive(Debug, Default, PartialEq, Eq)]
pub struct Names {
    pub advert: Vec<Service>,
    /// For each member that can be told, what the advert leaves out.
    pub told: HashMap<PublicKey, Vec<Service>>,
    /// Services some member may not use that the advert names all the same,
    /// with the members that may use them and cannot be told (they predate
    /// 0.12.0).
    pub waits: HashMap<String, Vec<PublicKey>>,
}

/// Sort `offered` for `members` (without this device), of which `takes`
/// can be told.
pub fn sort(
    offered: &[Service],
    access: &Access,
    members: &[PublicKey],
    takes: impl Fn(&PublicKey) -> bool,
) -> Names {
    // Not only members' rules: a device added back is refused from its first
    // advert on.
    let open_to_all = access.default_rule(Group::Services) == Rule::Allow
        && access.blocked().is_empty()
        && !access.devices().iter().any(|d| {
            access
                .own_rule(d, Group::Services)
                .is_some_and(|r| r != Rule::Allow)
        });
    let mut names = Names {
        told: members
            .iter()
            .filter(|m| takes(m))
            .map(|m| (*m, Vec::new()))
            .collect(),
        ..Names::default()
    };
    for s in offered {
        if open_to_all && access.service_rule(&s.name) == ServiceRule::Everyone {
            names.advert.push(s.clone());
            continue;
        }
        let may: Vec<PublicKey> = members
            .iter()
            .filter(|m| access.service_access(m, Some(&s.name)) == Rule::Allow)
            .copied()
            .collect();
        let old: Vec<PublicKey> = may.iter().filter(|m| !takes(m)).copied().collect();
        if !old.is_empty() {
            names.advert.push(s.clone());
            if may.len() < members.len() {
                names.waits.insert(s.name.clone(), old);
            }
            continue;
        }
        for m in may {
            if let Some(list) = names.told.get_mut(&m) {
                list.push(s.clone());
            }
        }
    }
    names
}

#[cfg(test)]
mod tests {
    use super::*;
    use noscat_core::services::ServiceKind;

    fn names(v: &[Service]) -> Vec<&str> {
        v.iter().map(|s| s.name.as_str()).collect()
    }

    #[test]
    fn a_name_goes_only_to_those_who_may_use_the_service() {
        let dir = std::env::temp_dir().join(format!("noscat-names-{}", rand::random::<u64>()));
        std::fs::create_dir_all(&dir).unwrap();
        let mut a = Access::load(&dir).unwrap();
        let [x, y, old] = [(); 3].map(|()| noscat_core::Identity::generate().public_key());
        let all = [x, y, old];
        let offered = ["wiki", "mine", "off", "5173"]
            .map(|n| Service::local(n, 80, ServiceKind::Web))
            .to_vec();
        a.set_service_rule("mine", ServiceRule::chosen([&x]))
            .unwrap();
        a.set_service_rule("off", ServiceRule::Nobody).unwrap();
        let takes = |m: &PublicKey| *m != old;

        let n = sort(&offered, &a, &all, takes);
        assert_eq!(names(&n.advert), ["wiki", "5173"]);
        assert_eq!(names(&n.told[&x]), ["mine"]);
        assert!(n.told[&y].is_empty(), "told that there is nothing for it");
        assert!(!n.told.contains_key(&old) && n.waits.is_empty());

        // A chosen member that cannot be told: named to all, as before.
        a.set_service_rule("mine", ServiceRule::chosen([&x, &old]))
            .unwrap();
        let n = sort(&offered, &a, &all, takes);
        assert_eq!(names(&n.advert), ["wiki", "mine", "5173"]);
        assert!(n.told[&x].is_empty());
        assert_eq!(n.waits, HashMap::from([("mine".to_string(), vec![old])]));
        a.set_service_rule("mine", ServiceRule::Nobody).unwrap();

        // A member refused services learns no names, not even everyone's.
        a.set_blocked(&y, true).unwrap();
        let n = sort(&offered, &a, &[x, y], takes);
        assert!(n.advert.is_empty());
        assert_eq!(names(&n.told[&x]), ["wiki", "5173"]);
        assert!(n.told[&y].is_empty());
        // Removed from the mesh, it stays blocked, and its return is no leak.
        let n = sort(&offered, &a, &[x], takes);
        assert!(n.advert.is_empty());
        // An old member waits; nobody in the mesh is kept from the name.
        let n = sort(&offered, &a, &[x, old], takes);
        assert_eq!(names(&n.advert), ["wiki", "5173"]);
        assert!(n.waits.is_empty());
        a.set_blocked(&y, false).unwrap();

        // Alone in the mesh, a chosen or closed service is not named.
        assert_eq!(
            names(&sort(&offered, &a, &[], takes).advert),
            ["wiki", "5173"]
        );
        a.set(None, Group::Services, Some(Rule::Deny)).unwrap();
        assert!(sort(&offered, &a, &[], takes).advert.is_empty());
        let _ = std::fs::remove_dir_all(&dir);
    }
}

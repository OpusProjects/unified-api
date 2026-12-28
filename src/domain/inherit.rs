use std::borrow::Cow;
use std::collections::{BTreeSet, HashMap, HashSet};

use serde_json::Value;

use crate::domain::dataset::{Group, HostVars};

// `inherit=true`: the vars a host gets from its groups, read as if they were
// its own.
//
// A dataset keeps a group's vars on the group, once, and leaves resolving them
// to the consumer. Ansible does it; a consumer that wants a row per host would
// have to rebuild the group tree to learn one value. This answers it for the
// names a request asks for, and only for those: resolving every var of every
// group onto every host is the duplication that was taken out of the datasets
// on purpose (see docs/connectors.md, "What lands where").
//
// The order is Ansible's: a host's own var first, then the deepest group that
// has it, then `all`. Between two groups at one depth the last one by name
// wins. `ansible_group_priority` is not read, and a template (`{{ ... }}`)
// comes back as it was written: evaluating it takes Ansible.

// One group, however the caller holds its names: owned in a source, borrowed in
// a view.
pub struct GroupRef<'a, H, C> {
    pub name: &'a str,
    pub hosts: &'a [H],
    pub children: &'a [C],
    pub vars: Option<&'a HostVars>,
}

impl<'a> From<(&'a String, &'a Group)> for GroupRef<'a, String, String> {
    fn from((name, group): (&'a String, &'a Group)) -> Self {
        GroupRef {
            name,
            hosts: &group.hosts,
            children: &group.children,
            vars: group.vars.as_ref(),
        }
    }
}

pub struct Inherited<'a> {
    // The names a row holds: every top-level var the request could read
    names: BTreeSet<&'a str>,
    // What `all` says, for a host no nearer group answers
    everywhere: HashMap<&'a str, &'a Value>,
    by_host: HashMap<&'a str, HashMap<&'a str, &'a Value>>,
}

impl<'a> Inherited<'a> {
    // `paths` are the names in `fields` and in the keys of `filter`, dotted
    // ones included.
    pub fn resolve<H, C>(
        groups: impl IntoIterator<Item = GroupRef<'a, H, C>>,
        paths: impl IntoIterator<Item = &'a str>,
    ) -> Inherited<'a>
    where
        H: AsRef<str> + 'a,
        C: AsRef<str> + 'a,
    {
        // `monitor.name` is a var of that name or a path into `monitor`
        // (domain::var_path), so both are looked for.
        let names: BTreeSet<&'a str> = paths
            .into_iter()
            .flat_map(|path| [path, root(path)])
            .collect();

        // By name, so ties and cycles resolve the same way on every call: the
        // groups come from a HashMap, whose order is random.
        let mut groups: Vec<GroupRef<'a, H, C>> = groups.into_iter().collect();
        groups.sort_by_key(|g| g.name);
        let index: HashMap<&'a str, usize> = groups
            .iter()
            .enumerate()
            .map(|(i, g)| (g.name, i))
            .collect();
        // A child nobody defines is an empty group to Ansible: nothing to walk.
        let children: Vec<Vec<usize>> = groups
            .iter()
            .map(|g| {
                g.children
                    .iter()
                    .filter_map(|c| index.get(c.as_ref()).copied())
                    .collect()
            })
            .collect();

        let mut everywhere = HashMap::new();
        let mut carriers: Vec<(usize, HashMap<&'a str, &'a Value>)> = Vec::new();
        for (i, group) in groups.iter().enumerate() {
            let wanted: HashMap<&'a str, &'a Value> = names
                .iter()
                .filter_map(|name| Some((*name, group.vars?.get(*name)?)))
                .collect();
            if wanted.is_empty() {
                continue;
            }
            // `all` means every host, whether or not it lists them
            if group.name == "all" {
                everywhere = wanted;
            } else {
                carriers.push((i, wanted));
            }
        }

        // Weakest first, so a stronger group overwrites. The sort is stable and
        // the groups are in name order, which settles the ties.
        let depth = depths(&groups, &children);
        carriers.sort_by_key(|(i, _)| depth[*i]);

        let mut by_host: HashMap<&'a str, HashMap<&'a str, &'a Value>> = HashMap::new();
        for (i, wanted) in carriers {
            for host in members(i, &groups, &children) {
                by_host
                    .entry(host)
                    .or_default()
                    .extend(wanted.iter().map(|(name, value)| (*name, *value)));
            }
        }

        Inherited {
            names,
            everywhere,
            by_host,
        }
    }

    // A host's row: the requested names alone, its own value for each one it
    // has and the inherited one for the rest.
    pub fn row(&self, host: &str, own: &HostVars) -> HostVars {
        let from_groups = self.by_host.get(host);
        self.names
            .iter()
            .filter_map(|name| {
                let value = match own.get(*name) {
                    Some(value) => value,
                    // The host's own `monitor` answers `monitor.name`, even by
                    // not having it: a var is inherited whole or not at all.
                    None if own.contains_key(root(name)) => return None,
                    None => from_groups
                        .and_then(|vars| vars.get(name))
                        .or_else(|| self.everywhere.get(name))?,
                };
                Some((name.to_string(), value.clone()))
            })
            .collect()
    }
}

// A host's vars for a request: its row when the request inherits, its own vars
// untouched when it does not.
pub fn view<'v>(inherited: Option<&Inherited>, host: &str, own: &'v HostVars) -> Cow<'v, HostVars> {
    match inherited {
        Some(inherited) => Cow::Owned(inherited.row(host, own)),
        None => Cow::Borrowed(own),
    }
}

fn root(path: &str) -> &str {
    path.split('.').next().unwrap_or(path)
}

// How far below `all` each group sits, by its longest way down, as Ansible
// counts it. A group with no parent is a child of `all`.
fn depths<H, C>(groups: &[GroupRef<H, C>], children: &[Vec<usize>]) -> Vec<usize> {
    let mut depth: Vec<usize> = groups
        .iter()
        .map(|g| usize::from(g.name != "all"))
        .collect();
    // One level settles per round, so a tree is done in as many rounds as it is
    // deep. Two groups that contain each other would go on for ever: no real
    // depth exceeds the number of groups, which is where it stops.
    for _ in 0..groups.len() {
        let mut changed = false;
        for (parent, below) in children.iter().enumerate() {
            for child in below {
                if groups[*child].name != "all" && depth[*child] <= depth[parent] {
                    depth[*child] = depth[parent] + 1;
                    changed = true;
                }
            }
        }
        if !changed {
            break;
        }
    }
    depth
}

// Every host in a group or in a group below it.
fn members<'a, H, C>(
    start: usize,
    groups: &[GroupRef<'a, H, C>],
    children: &[Vec<usize>],
) -> HashSet<&'a str>
where
    H: AsRef<str>,
{
    let mut hosts = HashSet::new();
    let mut seen = HashSet::from([start]);
    let mut pending = vec![start];
    while let Some(i) = pending.pop() {
        hosts.extend(groups[i].hosts.iter().map(AsRef::as_ref));
        pending.extend(children[i].iter().copied().filter(|c| seen.insert(*c)));
    }
    hosts
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn row(groups: Value, paths: &[&str], own: Value) -> Value {
        let groups: HashMap<String, Group> = serde_json::from_value(groups).unwrap();
        let own: HostVars = serde_json::from_value(own).unwrap();
        let inherited =
            Inherited::resolve(groups.iter().map(GroupRef::from), paths.iter().copied());
        json!(inherited.row("web01", &own))
    }

    #[test]
    fn a_host_takes_what_its_group_says_and_only_what_was_asked() {
        let groups = json!({
            "web": { "hosts": ["web01"], "vars": { "tier": "front", "secret": "x" } },
            "db": { "hosts": ["db01"], "vars": { "tier": "back" } }
        });
        assert_eq!(
            row(groups, &["tier", "os"], json!({ "os": "linux", "ram": 8 })),
            json!({ "tier": "front", "os": "linux" })
        );
    }

    #[test]
    fn the_host_wins_then_the_deepest_group_then_all() {
        let groups = json!({
            "all": { "vars": { "a": "all", "b": "all", "c": "all", "d": "all" } },
            "prod": { "children": ["web"], "vars": { "a": "prod", "b": "prod", "c": "prod" } },
            "web": { "hosts": ["web01"], "vars": { "a": "web", "b": "web" } }
        });
        assert_eq!(
            row(groups, &["a", "b", "c", "d"], json!({ "a": "host" })),
            json!({ "a": "host", "b": "web", "c": "prod", "d": "all" })
        );
    }

    #[test]
    fn a_null_of_its_own_is_still_the_hosts_answer() {
        let groups = json!({ "web": { "hosts": ["web01"], "vars": { "tier": "front" } } });
        assert_eq!(
            row(groups, &["tier"], json!({ "tier": null })),
            json!({ "tier": null })
        );
    }

    #[test]
    fn at_one_depth_the_last_name_wins() {
        let groups = json!({
            "a_first": { "hosts": ["web01"], "vars": { "x": 1 } },
            "z_last": { "hosts": ["web01"], "vars": { "x": 2 } }
        });
        assert_eq!(row(groups, &["x"], json!({})), json!({ "x": 2 }));
    }

    #[test]
    fn depth_is_the_longest_way_down() {
        // `a_deep` is under `top` directly and through `middle`: the longer way
        // counts, so it beats `z_rival`, which would win a tie by its name
        let groups = json!({
            "top": { "children": ["a_deep", "middle", "z_rival"] },
            "middle": { "children": ["a_deep"] },
            "a_deep": { "hosts": ["web01"], "vars": { "x": "deep" } },
            "z_rival": { "hosts": ["web01"], "vars": { "x": "rival" } }
        });
        assert_eq!(row(groups, &["x"], json!({})), json!({ "x": "deep" }));
    }

    #[test]
    fn groups_that_contain_each_other_still_answer() {
        let groups = json!({
            "a": { "children": ["b"], "vars": { "x": 1 } },
            "b": { "children": ["a", "nobody"], "hosts": ["web01"], "vars": { "y": 2 } }
        });
        assert_eq!(
            row(groups, &["x", "y"], json!({})),
            json!({ "x": 1, "y": 2 })
        );
    }

    #[test]
    fn a_dotted_name_inherits_its_root_whole_or_not_at_all() {
        let groups = json!({
            "web": { "hosts": ["web01"], "vars": { "monitor": { "name": "m", "port": 1 }, "monitor.name": "flat" } }
        });
        assert_eq!(
            row(groups.clone(), &["monitor.port"], json!({})),
            json!({ "monitor": { "name": "m", "port": 1 } })
        );
        assert_eq!(
            row(
                groups,
                &["monitor.name"],
                json!({ "monitor": { "port": 9 } })
            ),
            json!({ "monitor": { "port": 9 } })
        );
    }
}

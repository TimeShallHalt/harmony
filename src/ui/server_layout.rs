//! A local server rail arrangement over the servers this account can see.

use std::{
    collections::{HashMap, HashSet},
    sync::Arc,
};

use serde::{Deserialize, Serialize};
use yapfast_core::chat::{ChatServer, ServerFolder};

#[derive(Clone, Default, PartialEq, Deserialize, Serialize)]
#[serde(default)]
pub(super) struct ServerLayout {
    entries: Vec<Entry>,
    next_folder: u64,
}

#[derive(Clone, PartialEq, Deserialize, Serialize)]
enum Entry {
    Server(String),
    Folder(Folder),
}

#[derive(Clone, PartialEq, Deserialize, Serialize)]
struct Folder {
    id: String,
    name: Option<String>,
    color: Option<u32>,
    members: Vec<String>,
}

impl Entry {
    fn id(&self) -> &str {
        match self {
            Self::Server(id) => id,
            Self::Folder(folder) => &folder.id,
        }
    }

    fn servers(&self) -> &[String] {
        match self {
            Self::Server(id) => std::slice::from_ref(id),
            Self::Folder(folder) => &folder.members,
        }
    }

    fn visible(&self, known: &HashSet<&str>) -> bool {
        self.servers().iter().any(|id| known.contains(id.as_str()))
    }
}

impl ServerLayout {
    pub fn arranged(&self, servers: &[Arc<ChatServer>]) -> Vec<Arc<ChatServer>> {
        let mut visible: HashMap<&str, &Arc<ChatServer>> = servers
            .iter()
            .map(|server| (server.id.as_str(), server))
            .collect();
        let mut arranged = Vec::with_capacity(visible.len());
        for entry in self.merged(servers) {
            let folder = match &entry {
                Entry::Server(_) => None,
                Entry::Folder(folder) => Some(ServerFolder {
                    id: folder.id.clone(),
                    name: folder.name.clone(),
                    color: folder.color,
                }),
            };
            for id in entry.servers() {
                let Some(server) = visible.remove(id.as_str()) else {
                    continue;
                };
                if server.folder == folder {
                    arranged.push(Arc::clone(server));
                } else {
                    let mut server = server.as_ref().clone();
                    server.folder.clone_from(&folder);
                    arranged.push(Arc::new(server));
                }
            }
        }
        arranged
    }

    /// Merge current server details into the saved order, retaining each
    /// missing server's position for when it next appears.
    fn merged(&self, servers: &[Arc<ChatServer>]) -> Vec<Entry> {
        let mut entries = self.entries.clone();
        let mut placed: HashSet<String> =
            entries.iter().flat_map(Entry::servers).cloned().collect();
        let remote_folders: HashMap<&str, &ServerFolder> = servers
            .iter()
            .filter_map(|server| server.folder.as_ref())
            .map(|folder| (folder.id.as_str(), folder))
            .collect();
        for entry in &mut entries {
            if let Entry::Folder(folder) = entry
                && let Some(remote) = remote_folders.get(folder.id.as_str())
            {
                folder.name.clone_from(&remote.name);
                folder.color = remote.color;
            }
        }
        for server in servers {
            if !placed.insert(server.id.clone()) {
                continue;
            }
            if let Some(folder) = &server.folder {
                let remembered = entries.iter_mut().find_map(|entry| match entry {
                    Entry::Folder(known) if known.id == folder.id => Some(known),
                    _ => None,
                });
                if let Some(remembered) = remembered {
                    remembered.members.push(server.id.clone());
                } else {
                    entries.push(Entry::Folder(Folder {
                        id: folder.id.clone(),
                        name: folder.name.clone(),
                        color: folder.color,
                        members: vec![server.id.clone()],
                    }));
                }
            } else {
                entries.push(Entry::Server(server.id.clone()));
            }
        }
        entries
    }

    pub fn move_server(
        &mut self,
        servers: &[Arc<ChatServer>],
        source: &str,
        target: &str,
        placement: i32,
    ) -> bool {
        if source == target || !(-1..=1).contains(&placement) {
            return false;
        }
        let known: HashSet<&str> = servers.iter().map(|server| server.id.as_str()).collect();
        if !known.contains(source) {
            return false;
        }
        let before = self.merged(servers);
        let Some((source_row, source_member)) = position(&before, source) else {
            return false;
        };
        let Some((target_row, target_member)) = position(&before, target) else {
            return false;
        };
        if (target_member.is_some() && !known.contains(target))
            || !before[target_row].visible(&known)
        {
            return false;
        }

        let mut entries = before.clone();
        let source = if let Some(index) = source_member {
            let Entry::Folder(folder) = &mut entries[source_row] else {
                unreachable!("positions with a member point into folders");
            };
            folder.members.remove(index)
        } else {
            let Entry::Server(id) = entries.remove(source_row) else {
                return false;
            };
            id
        };
        let (target_row, target_member) = position(&entries, target).expect("the target remains");
        let mut next_folder = self.next_folder;
        match (&mut entries[target_row], target_member, placement) {
            (Entry::Folder(folder), Some(index), side) => {
                folder
                    .members
                    .insert(index + usize::from(side >= 0), source);
            }
            (Entry::Folder(folder), None, 0) => folder.members.push(source),
            (Entry::Server(_), None, 0) => {
                let Some(first) = next_folder.checked_add(1) else {
                    return false;
                };
                let Some((number, id)) = (first..=u64::MAX)
                    .map(|number| (number, format!("harmony-folder:{number}")))
                    .find(|(_, id)| entries.iter().all(|entry| entry.id() != id))
                else {
                    return false;
                };
                next_folder = number;
                entries[target_row] = Entry::Folder(Folder {
                    id,
                    name: None,
                    color: None,
                    members: vec![target.to_owned(), source],
                });
            }
            (_, None, side) => {
                entries.insert(target_row + usize::from(side > 0), Entry::Server(source))
            }
            (Entry::Server(_), Some(_), _) => unreachable!("only folders contain members"),
        }
        entries.retain(|entry| !entry.servers().is_empty());
        if entries == before {
            return false;
        }
        self.entries = entries;
        self.next_folder = next_folder;
        true
    }

    pub fn move_relative(
        &mut self,
        servers: &[Arc<ChatServer>],
        source: &str,
        command: &str,
    ) -> bool {
        let entries = self.merged(servers);
        let Some((row, member)) = position(&entries, source) else {
            return false;
        };
        let visible: HashSet<&str> = servers.iter().map(|server| server.id.as_str()).collect();
        let target = match command {
            "unfolder" if member.is_some() => Some((entries[row].id(), 1)),
            "group-previous" => adjacent(&entries, row, -1, |entry| entry.visible(&visible))
                .map(|entry| (entry.id(), 0)),
            "up" | "down" => {
                let side = if command == "up" { -1 } else { 1 };
                if let Some(member) = member {
                    adjacent(entries[row].servers(), member, side, |id| {
                        visible.contains(id.as_str())
                    })
                    .map(|id| (id.as_str(), side))
                } else {
                    adjacent(&entries, row, side, |entry| entry.visible(&visible))
                        .map(|entry| (entry.id(), side))
                }
            }
            _ => None,
        };
        target.is_some_and(|(target, side)| self.move_server(servers, source, target, side))
    }
}

/// The top-level row and its member index, if the target is inside a folder.
fn position(entries: &[Entry], id: &str) -> Option<(usize, Option<usize>)> {
    entries.iter().enumerate().find_map(|(row, entry)| {
        if entry.id() == id {
            Some((row, None))
        } else {
            entry
                .servers()
                .iter()
                .position(|member| member == id)
                .map(|index| (row, Some(index)))
        }
    })
}

fn adjacent<T>(items: &[T], at: usize, side: i32, visible: impl Fn(&T) -> bool) -> Option<&T> {
    if side < 0 {
        items[..at].iter().rev().find(|item| visible(item))
    } else {
        items[at + 1..].iter().find(|item| visible(item))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn server(id: &str) -> Arc<ChatServer> {
        Arc::new(ChatServer {
            id: id.into(),
            discord: true,
            ..Default::default()
        })
    }

    fn member(id: &str, name: &str) -> Arc<ChatServer> {
        let mut server = server(id);
        Arc::make_mut(&mut server).folder = Some(ServerFolder {
            id: "discord-folder:7".into(),
            name: Some(name.into()),
            color: Some(0x204060),
        });
        server
    }

    fn order(layout: &ServerLayout, servers: &[Arc<ChatServer>]) -> Vec<(String, Option<String>)> {
        layout
            .arranged(servers)
            .into_iter()
            .map(|server| {
                (
                    server.id.clone(),
                    server.folder.as_ref().map(|folder| folder.id.clone()),
                )
            })
            .collect()
    }

    #[test]
    fn drag_edges_reorder_and_card_centers_create_or_extend_folders() {
        let servers = [server("a"), server("b"), server("c"), server("d")];
        let mut layout = ServerLayout::default();
        assert!(layout.move_server(&servers, "d", "a", -1));
        assert!(layout.move_server(&servers, "b", "a", 0));
        assert!(layout.move_server(&servers, "c", "harmony-folder:1", 0));
        assert!(layout.move_server(&servers, "c", "b", -1));
        assert!(!layout.move_server(&servers, "c", "b", -1));
        assert_eq!(
            order(&layout, &servers),
            [
                ("d".into(), None),
                ("a".into(), Some("harmony-folder:1".into())),
                ("c".into(), Some("harmony-folder:1".into())),
                ("b".into(), Some("harmony-folder:1".into())),
            ]
        );
        assert!(layout.move_server(&servers, "a", "harmony-folder:1", -1));
        assert!(layout.move_server(&servers, "c", "harmony-folder:1", 1));
        assert!(layout.move_server(&servers, "b", "harmony-folder:1", 1));
        assert_eq!(
            order(&layout, &servers),
            [
                ("d".into(), None),
                ("a".into(), None),
                ("b".into(), None),
                ("c".into(), None),
            ]
        );
    }

    #[test]
    fn persisted_order_survives_missing_servers_and_merges_new_servers_once() {
        let servers = [
            server("a"),
            member("b", "Old"),
            member("c", "Old"),
            server("d"),
        ];
        let mut layout = ServerLayout::default();
        assert!(layout.move_server(&servers, "d", "b", -1));
        assert!(layout.move_server(&servers, "a", "discord-folder:7", 1));
        let online = [
            server("a"),
            member("c", "New"),
            member("e", "New"),
            server("d"),
        ];
        assert!(!layout.move_server(&online, "a", "b", 0));
        assert!(layout.move_relative(&online, "e", "up"));
        let layout: ServerLayout =
            serde_json::from_str(&serde_json::to_string(&layout).unwrap()).unwrap();

        let returned = [
            member("b", "New"),
            member("c", "New"),
            member("e", "New"),
            server("a"),
            server("d"),
            server("f"),
            server("d"),
        ];
        let arranged = layout.arranged(&returned);
        assert_eq!(
            arranged
                .iter()
                .map(|server| server.id.as_str())
                .collect::<Vec<_>>(),
            ["d", "b", "e", "c", "a", "f"]
        );
        assert!(arranged[..4].iter().all(|server| {
            let folder = server.folder.as_ref().unwrap();
            folder.id == "discord-folder:7"
                && folder.name.as_deref() == Some("New")
                && folder.color == Some(0x204060)
        }));
        assert!(Arc::ptr_eq(&arranged[4], &returned[3]));
    }

    #[test]
    fn keyboard_actions_reorder_group_and_release_servers() {
        let servers = [server("a"), server("b"), server("c")];
        let mut layout = ServerLayout::default();
        assert!(!layout.move_relative(&servers, "a", "up"));
        assert!(layout.move_relative(&servers, "a", "down"));
        assert!(layout.move_relative(&servers, "a", "group-previous"));
        assert!(layout.move_relative(&servers, "a", "up"));
        assert!(layout.move_relative(&servers, "a", "unfolder"));
        assert_eq!(
            order(&layout, &servers),
            [
                ("b".into(), Some("harmony-folder:1".into())),
                ("a".into(), None),
                ("c".into(), None),
            ]
        );
    }
}

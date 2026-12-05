//! Turns a parsed [`Manifest`] into a validated room graph.
//!
//! Validation is split into errors, which refuse to produce a graph at all, and
//! warnings, which describe a graph that works but probably is not what the
//! author meant. The server runs this at startup and refuses to serve on any
//! error, so a broken manifest can never surface as a runtime surprise.

use std::collections::{HashMap, HashSet, VecDeque};
use std::path::Path;

use crate::library;
use crate::manifest::{DoorDef, Manifest, Order, SUPPORTED_VERSION, Side};
use crate::path as libpath;

#[derive(Debug, Clone, serde::Serialize)]
pub struct Door {
    /// Destination room id.
    pub to: String,
    /// Plaque text: the door's `label`, or the destination room's name.
    pub name: String,
}

#[derive(Debug, Clone, Default, serde::Serialize)]
pub struct Doors {
    pub left: Vec<Door>,
    pub right: Vec<Door>,
}

impl Doors {
    fn side_mut(&mut self, side: Side) -> &mut Vec<Door> {
        match side {
            Side::Left => &mut self.left,
            Side::Right => &mut self.right,
        }
    }

    fn all(&self) -> impl Iterator<Item = &Door> {
        self.left.iter().chain(&self.right)
    }
}

#[derive(Debug, Clone, serde::Serialize)]
pub struct Room {
    pub id: String,
    pub name: String,
    /// Root-relative folder, or `None` for a room that only joins others.
    /// Never serialized — it would leak library paths to the client.
    #[serde(skip)]
    pub rel_path: Option<String>,
    #[serde(skip)]
    pub order: Order,
    /// Whether the slideshow plays this room.
    pub slideshow: bool,
    pub doors: Doors,
}

/// The validated graph.
#[derive(Debug)]
pub struct Museum {
    rooms: Vec<Room>,
    by_id: HashMap<String, usize>,
    entrance: String,
}

impl Museum {
    pub fn entrance(&self) -> &str {
        &self.entrance
    }

    pub fn rooms(&self) -> &[Room] {
        &self.rooms
    }

    pub fn room(&self, id: &str) -> Option<&Room> {
        self.by_id.get(id).map(|&index| &self.rooms[index])
    }
}

#[derive(Debug)]
pub struct Validated {
    pub museum: Museum,
    pub warnings: Vec<String>,
}

/// Validates a manifest against the library root and builds the graph.
///
/// On `Err`, every problem found is reported at once rather than just the
/// first, so one `lumier check` run is enough to fix the file.
pub fn build(manifest: &Manifest, root: &Path) -> Result<Validated, Vec<String>> {
    let mut errors = Vec::new();

    if manifest.version != SUPPORTED_VERSION {
        errors.push(format!(
            "version {} is not supported; this build understands version {SUPPORTED_VERSION}",
            manifest.version
        ));
    }

    // --- rooms -------------------------------------------------------------
    let mut rooms: Vec<Room> = Vec::with_capacity(manifest.rooms.len());
    let mut by_id: HashMap<String, usize> = HashMap::new();

    let mut declare = |room: Room, errors: &mut Vec<String>| {
        if let Some(bad) = invalid_id_reason(&room.id) {
            errors.push(format!("room id {:?}: {bad}", room.id));
        }
        if by_id.contains_key(&room.id) {
            errors.push(format!("room id {:?} is declared more than once", room.id));
            return;
        }
        by_id.insert(room.id.clone(), rooms.len());
        rooms.push(room);
    };

    for definition in &manifest.rooms {
        if let Some(rel_path) = &definition.path {
            match libpath::resolve(root, rel_path) {
                Ok(resolved) if !resolved.is_dir() => errors.push(format!(
                    "room {:?}: path {rel_path:?} is not a directory",
                    definition.id
                )),
                Err(error) => errors.push(format!("room {:?}: {error}", definition.id)),
                Ok(_) => {}
            }
        }

        declare(
            Room {
                id: definition.id.clone(),
                name: definition.name.clone(),
                rel_path: definition.path.clone(),
                order: definition.order,
                slideshow: definition.slideshow,
                doors: Doors::default(),
            },
            &mut errors,
        );
    }

    // --- children ----------------------------------------------------------
    // Grown only once every declared room is known, so a folder that a
    // declared room hangs stays that room's rather than gaining a twin.
    let declared: HashSet<String> = manifest
        .rooms
        .iter()
        .filter_map(|definition| definition.path.clone())
        .collect();
    let mut grown_doors: Vec<DoorDef> = Vec::new();

    for definition in &manifest.rooms {
        let Some(children) = &definition.children else {
            continue;
        };
        let Some(parent_path) = children.path.as_ref().or(definition.path.as_ref()) else {
            errors.push(format!(
                "room {:?}: children needs a path, as the room hangs no folder",
                definition.id
            ));
            continue;
        };
        let parent_path = parent_path.trim_end_matches('/');
        let names = match child_folders(root, parent_path) {
            Ok(names) => names,
            Err(error) => {
                errors.push(format!("room {:?}: children: {error}", definition.id));
                continue;
            }
        };

        for name in names {
            let rel_path = if parent_path.is_empty() {
                name.clone()
            } else {
                format!("{parent_path}/{name}")
            };
            if declared.contains(&rel_path) {
                continue;
            }
            let id = child_id(&definition.id, &rel_path);
            declare(
                Room {
                    id: id.clone(),
                    name,
                    rel_path: Some(rel_path),
                    order: children.order,
                    slideshow: children.slideshow,
                    doors: Doors::default(),
                },
                &mut errors,
            );
            grown_doors.push(DoorDef {
                from: definition.id.clone(),
                to: id,
                side: children.side,
                label: None,
                reciprocal: true,
            });
        }
    }

    if !by_id.contains_key(&manifest.entrance) {
        errors.push(format!(
            "entrance {:?} is not a declared room",
            manifest.entrance
        ));
    }

    // --- doors -------------------------------------------------------------
    // Hung only once the rooms are known to exist, so a dangling reference is
    // reported rather than panicking on lookup.
    let mut hung: HashSet<(String, String)> = HashSet::new();
    let mut warnings = Vec::new();

    for door in manifest.doors.iter().chain(&grown_doors) {
        let mut dangling = false;
        for (role, id) in [("from", &door.from), ("to", &door.to)] {
            if !by_id.contains_key(id) {
                errors.push(format!("door {role}: {id:?} is not a declared room"));
                dangling = true;
            }
        }
        if dangling {
            continue;
        }
        if door.from == door.to {
            errors.push(format!("door from {:?} leads to itself", door.from));
            continue;
        }
        if !errors.is_empty() {
            // Room list may be incomplete; hanging doors now would be noise.
            continue;
        }

        let to_name = rooms[by_id[&door.to]].name.clone();
        let from_name = rooms[by_id[&door.from]].name.clone();

        if !hung.insert((door.from.clone(), door.to.clone())) {
            warnings.push(format!(
                "more than one door leads from {:?} to {:?}",
                door.from, door.to
            ));
        }
        rooms[by_id[&door.from]]
            .doors
            .side_mut(door.side)
            .push(Door {
                to: door.to.clone(),
                name: door.label.clone().unwrap_or(to_name),
            });

        if door.reciprocal {
            if hung.insert((door.to.clone(), door.from.clone())) {
                rooms[by_id[&door.to]]
                    .doors
                    .side_mut(door.side.opposite())
                    .push(Door {
                        to: door.from.clone(),
                        name: from_name,
                    });
            } else {
                warnings.push(format!(
                    "the way back from {:?} to {:?} is already a door; \
                     set reciprocal: false on one of them",
                    door.to, door.from
                ));
            }
        }
    }

    if !errors.is_empty() {
        return Err(errors);
    }

    let museum = Museum {
        rooms,
        by_id,
        entrance: manifest.entrance.clone(),
    };

    warnings.extend(unreachable_rooms(&museum));
    warnings.extend(duplicate_paths(&museum));
    warnings.extend(unclaimed_folders(&museum, root));

    Ok(Validated { museum, warnings })
}

fn invalid_id_reason(id: &str) -> Option<&'static str> {
    if id.is_empty() {
        return Some("must not be empty");
    }
    if !id
        .chars()
        .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '_' || c == '-')
    {
        return Some("may only contain lowercase letters, digits, `_` and `-`");
    }
    None
}

/// The subfolders of `rel_path` that become rooms, in natural name order so
/// the doors line up the way a file browser lists the folders.
fn child_folders(root: &Path, rel_path: &str) -> Result<Vec<String>, String> {
    let dir = libpath::resolve(root, rel_path).map_err(|error| error.to_string())?;
    let read =
        std::fs::read_dir(&dir).map_err(|error| format!("cannot read {rel_path:?}: {error}"))?;
    let mut names = Vec::new();
    for entry in read {
        let entry = entry.map_err(|error| format!("cannot read {rel_path:?}: {error}"))?;
        // `file_type` does not follow symlinks, so a link never grows a room;
        // the scan would refuse what it points at anyway if it left the root.
        if !entry.file_type().is_ok_and(|kind| kind.is_dir()) {
            continue;
        }
        // A name that is not UTF-8 cannot be a room name; `unclaimed_folders`
        // passes over it too.
        let Ok(name) = entry.file_name().into_string() else {
            continue;
        };
        if name.starts_with('.') {
            continue;
        }
        names.push(name);
    }
    names.sort_by(|a, b| natord::compare_ignore_case(a, b));
    Ok(names)
}

/// A grown room's id: the parent's id and a hash of the folder's path.
///
/// Folder names are free text and ids may not be, and numbering the children
/// would renumber every later sibling when a folder is added, moving rooms to
/// new URLs. A hash of the path stays put until the folder itself is renamed.
fn child_id(parent: &str, rel_path: &str) -> String {
    let digest = blake3::hash(rel_path.as_bytes()).to_hex();
    format!("{parent}-{}", &digest[..8])
}

/// Rooms the visitor can never walk to. A door is one-way unless reciprocal,
/// so this walks directed edges.
fn unreachable_rooms(museum: &Museum) -> Vec<String> {
    let mut seen = HashSet::from([museum.entrance.as_str()]);
    let mut queue = VecDeque::from([museum.entrance.as_str()]);

    while let Some(id) = queue.pop_front() {
        let Some(room) = museum.room(id) else {
            continue;
        };
        for door in room.doors.all() {
            if seen.insert(&door.to) {
                queue.push_back(&door.to);
            }
        }
    }

    museum
        .rooms()
        .iter()
        .filter(|room| !seen.contains(room.id.as_str()))
        .map(|room| {
            format!(
                "room {:?} cannot be reached from the entrance {:?}",
                room.id, museum.entrance
            )
        })
        .collect()
}

fn duplicate_paths(museum: &Museum) -> Vec<String> {
    let mut first_claim: HashMap<&str, &str> = HashMap::new();
    let mut warnings = Vec::new();
    for room in museum.rooms() {
        let Some(rel_path) = room.rel_path.as_deref() else {
            continue;
        };
        match first_claim.get(rel_path) {
            Some(other) => warnings.push(format!(
                "rooms {other:?} and {:?} both hang {rel_path:?}",
                room.id
            )),
            None => {
                first_claim.insert(rel_path, &room.id);
            }
        }
    }
    warnings
}

/// Folders under the root that hold images but belong to no room — the check
/// that catches a collection the author forgot to hang.
fn unclaimed_folders(museum: &Museum, root: &Path) -> Vec<String> {
    let claimed: HashSet<&str> = museum
        .rooms()
        .iter()
        .filter_map(|room| room.rel_path.as_deref())
        .collect();

    let mut warnings = Vec::new();
    // Symlinks are not followed, so this cannot be sent in a cycle.
    for entry in walkdir::WalkDir::new(root)
        .into_iter()
        .filter_map(Result::ok)
    {
        if !entry.file_type().is_dir() {
            continue;
        }
        let Ok(relative) = entry.path().strip_prefix(root) else {
            continue;
        };
        let Some(rel_path) = relative.to_str() else {
            continue;
        };
        if claimed.contains(rel_path) {
            continue;
        }
        // The root itself is spelled "" by a room that hangs it.
        if rel_path.is_empty() && claimed.contains("") {
            continue;
        }
        if holds_images(entry.path()) {
            warnings.push(format!(
                "{} holds images but no room hangs it",
                if rel_path.is_empty() {
                    "the root"
                } else {
                    rel_path
                }
            ));
        }
    }
    warnings.sort();
    warnings
}

fn holds_images(dir: &Path) -> bool {
    let Ok(entries) = std::fs::read_dir(dir) else {
        return false;
    };
    entries.filter_map(Result::ok).any(|entry| {
        entry.file_type().is_ok_and(|kind| kind.is_file())
            && entry
                .file_name()
                .to_str()
                .is_some_and(|name| library::kind_of(name).is_some())
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn build_in(dirs: &[&str], yaml: &str) -> (tmp::Dir, Result<Validated, Vec<String>>) {
        let dir = tmp::Dir::new();
        for sub in dirs {
            std::fs::create_dir_all(dir.path().join(sub)).unwrap();
            std::fs::write(dir.path().join(sub).join("a.png"), b"x").unwrap();
        }
        let root = libpath::canonical_root(dir.path()).unwrap();
        let manifest = Manifest::parse(yaml).unwrap();
        let result = build(&manifest, &root);
        (dir, result)
    }

    #[test]
    fn hangs_a_reciprocal_door_at_the_opposite_end() {
        let (_dir, result) = build_in(
            &["a", "b"],
            "version: 1\nentrance: a\n\
             rooms: [{id: a, name: A, path: a}, {id: b, name: B, path: b}]\n\
             doors: [{from: a, to: b, side: right}]\n",
        );
        let validated = result.unwrap();

        let a = validated.museum.room("a").unwrap();
        assert_eq!(a.doors.right.len(), 1);
        assert_eq!(a.doors.right[0].to, "b");
        assert_eq!(a.doors.right[0].name, "B");
        assert!(a.doors.left.is_empty());

        // Leaving by a right-hand door must arrive by a left-hand one, or
        // walking back and forth would not preserve direction.
        let b = validated.museum.room("b").unwrap();
        assert_eq!(b.doors.left.len(), 1);
        assert_eq!(b.doors.left[0].to, "a");
        assert!(b.doors.right.is_empty());
        assert!(validated.warnings.is_empty(), "{:?}", validated.warnings);
    }

    #[test]
    fn a_label_overrides_the_destination_name() {
        let (_dir, result) = build_in(
            &["a", "b"],
            "version: 1\nentrance: a\n\
             rooms: [{id: a, name: A, path: a}, {id: b, name: B, path: b}]\n\
             doors: [{from: a, to: b, side: right, label: こちらへ}]\n",
        );
        let validated = result.unwrap();
        assert_eq!(
            validated.museum.room("a").unwrap().doors.right[0].name,
            "こちらへ"
        );
        // Only the outbound plaque is relabelled.
        assert_eq!(validated.museum.room("b").unwrap().doors.left[0].name, "A");
    }

    #[test]
    fn one_way_doors_are_honoured() {
        let (_dir, result) = build_in(
            &["a", "b"],
            "version: 1\nentrance: a\n\
             rooms: [{id: a, name: A, path: a}, {id: b, name: B, path: b}]\n\
             doors: [{from: a, to: b, side: right, reciprocal: false}]\n",
        );
        let validated = result.unwrap();
        assert!(validated.museum.room("b").unwrap().doors.left.is_empty());
    }

    #[test]
    fn reports_every_error_at_once() {
        let (_dir, result) = build_in(
            &["a"],
            "version: 1\nentrance: nowhere\n\
             rooms: [{id: a, name: A, path: a}, {id: a, name: Again}, {id: \"Bad Id\", name: B}]\n\
             doors: [{from: a, to: ghost, side: right}]\n",
        );
        let errors = result.unwrap_err();
        let joined = errors.join("\n");
        assert!(joined.contains("declared more than once"), "{joined}");
        assert!(joined.contains("Bad Id"), "{joined}");
        assert!(joined.contains("entrance"), "{joined}");
        assert!(joined.contains("ghost"), "{joined}");
    }

    #[test]
    fn rejects_a_path_that_is_not_a_directory() {
        let dir = tmp::Dir::new();
        std::fs::write(dir.path().join("photo.png"), b"x").unwrap();
        let root = libpath::canonical_root(dir.path()).unwrap();
        let manifest = Manifest::parse(
            "version: 1\nentrance: a\nrooms: [{id: a, name: A, path: photo.png}]\n",
        )
        .unwrap();
        let errors = build(&manifest, &root).unwrap_err();
        assert!(errors.join("\n").contains("not a directory"));
    }

    #[test]
    fn rejects_a_path_outside_the_root() {
        let (_dir, result) = build_in(
            &["a"],
            "version: 1\nentrance: a\nrooms: [{id: a, name: A, path: ../elsewhere}]\n",
        );
        assert!(result.unwrap_err().join("\n").contains(".."));
    }

    #[test]
    fn warns_about_rooms_cut_off_from_the_entrance() {
        let (_dir, result) = build_in(
            &["a", "b", "c"],
            "version: 1\nentrance: a\n\
             rooms: [{id: a, name: A, path: a}, {id: b, name: B, path: b}, {id: c, name: C, path: c}]\n\
             doors: [{from: b, to: c, side: right}]\n",
        );
        let warnings = result.unwrap().warnings.join("\n");
        assert!(warnings.contains("\"b\" cannot be reached"), "{warnings}");
        assert!(warnings.contains("\"c\" cannot be reached"), "{warnings}");
    }

    #[test]
    fn warns_about_folders_nobody_hangs() {
        let (_dir, result) = build_in(
            &["hung", "forgotten", "forgotten/deeper"],
            "version: 1\nentrance: a\nrooms: [{id: a, name: A, path: hung}]\n",
        );
        let warnings = result.unwrap().warnings.join("\n");
        assert!(warnings.contains("forgotten holds images"), "{warnings}");
        assert!(
            warnings.contains("forgotten/deeper holds images"),
            "{warnings}"
        );
        assert!(!warnings.contains("hung holds images"), "{warnings}");
    }

    #[test]
    fn warns_when_two_rooms_hang_the_same_folder() {
        let (_dir, result) = build_in(
            &["shared"],
            "version: 1\nentrance: a\n\
             rooms: [{id: a, name: A, path: shared}, {id: b, name: B, path: shared}]\n\
             doors: [{from: a, to: b, side: right}]\n",
        );
        let warnings = result.unwrap().warnings.join("\n");
        assert!(warnings.contains("both hang"), "{warnings}");
    }

    #[test]
    fn grows_a_room_behind_a_door_for_each_subfolder() {
        let (_dir, result) = build_in(
            &["魚", "肉", "img10", "img2"],
            "version: 1\nentrance: hub\n\
             rooms: [{id: hub, name: Hub, children: {path: \"\", slideshow: false, order: taken}}]\n",
        );
        let validated = result.unwrap();
        assert!(validated.warnings.is_empty(), "{:?}", validated.warnings);

        let hub = validated.museum.room("hub").unwrap();
        let names: Vec<&str> = hub.doors.right.iter().map(|d| d.name.as_str()).collect();
        assert_eq!(names, ["img2", "img10", "肉", "魚"]);
        assert!(hub.doors.left.is_empty());

        let fish = validated.museum.room(&child_id("hub", "魚")).unwrap();
        assert_eq!(fish.name, "魚");
        assert_eq!(fish.rel_path.as_deref(), Some("魚"));
        assert_eq!(fish.order, Order::Taken);
        assert!(!fish.slideshow);
        assert_eq!(fish.doors.left[0].to, "hub");
        assert!(invalid_id_reason(&fish.id).is_none(), "{}", fish.id);
    }

    #[test]
    fn a_grown_id_does_not_depend_on_the_siblings() {
        let yaml =
            "version: 1\nentrance: hub\nrooms: [{id: hub, name: Hub, children: {path: \"\"}}]\n";
        let (_a, before) = build_in(&["b"], yaml);
        let (_b, after) = build_in(&["a", "b", "c"], yaml);
        let id = |validated: &Validated| {
            validated
                .museum
                .rooms()
                .iter()
                .find(|room| room.name == "b")
                .unwrap()
                .id
                .clone()
        };
        assert_eq!(id(&before.unwrap()), id(&after.unwrap()));
    }

    #[test]
    fn children_default_to_the_rooms_own_folder() {
        let (_dir, result) = build_in(
            &["photos", "photos/sea", "photos/sea/deeper"],
            "version: 1\nentrance: p\n\
             rooms: [{id: p, name: P, path: photos, children: {side: left}}]\n",
        );
        let validated = result.unwrap();
        let p = validated.museum.room("p").unwrap();
        assert_eq!(p.doors.left.len(), 1);
        let sea = validated.museum.room(&p.doors.left[0].to).unwrap();
        assert_eq!(sea.rel_path.as_deref(), Some("photos/sea"));
        assert_eq!(sea.doors.right[0].to, "p");
        // Only one level grows; a folder further down is still reported.
        let warnings = validated.warnings.join("\n");
        assert!(
            warnings.contains("photos/sea/deeper holds images"),
            "{warnings}"
        );
    }

    #[test]
    fn leaves_hidden_folders_and_declared_ones_alone() {
        let (_dir, result) = build_in(
            &["hand", "grown", ".lumier"],
            "version: 1\nentrance: hub\n\
             rooms: [{id: hub, name: Hub, children: {path: \"\"}}, \
                     {id: hand, name: By Hand, path: hand}]\n\
             doors: [{from: hub, to: hand, side: left}]\n",
        );
        let validated = result.unwrap();
        let hub = validated.museum.room("hub").unwrap();
        let grown: Vec<&str> = hub.doors.right.iter().map(|d| d.name.as_str()).collect();
        assert_eq!(grown, ["grown"]);
        assert_eq!(validated.museum.rooms().len(), 3);
        // The hidden folder is unhung on purpose, so it is reported as before.
        let warnings = validated.warnings.join("\n");
        assert!(warnings.contains(".lumier holds images"), "{warnings}");
    }

    #[test]
    fn children_need_a_folder() {
        let (_dir, result) = build_in(
            &["a"],
            "version: 1\nentrance: hub\n\
             rooms: [{id: hub, name: Hub, children: {}}, {id: x, name: X, children: {path: nowhere}}]\n",
        );
        let joined = result.unwrap_err().join("\n");
        assert!(joined.contains("children needs a path"), "{joined}");
        assert!(joined.contains("\"x\": children"), "{joined}");
    }

    #[test]
    fn warns_when_a_reciprocal_door_collides_with_an_explicit_one() {
        let (_dir, result) = build_in(
            &["a", "b"],
            "version: 1\nentrance: a\n\
             rooms: [{id: a, name: A, path: a}, {id: b, name: B, path: b}]\n\
             doors:\n  - {from: a, to: b, side: right}\n  - {from: b, to: a, side: left}\n",
        );
        let warnings = result.unwrap().warnings.join("\n");
        assert!(warnings.contains("already a door"), "{warnings}");
    }

    mod tmp {
        use std::path::{Path, PathBuf};
        use std::sync::atomic::{AtomicU32, Ordering};

        pub struct Dir(PathBuf);

        impl Dir {
            pub fn new() -> Self {
                static COUNTER: AtomicU32 = AtomicU32::new(0);
                let path = std::env::temp_dir().join(format!(
                    "lumier-museum-{}-{}",
                    std::process::id(),
                    COUNTER.fetch_add(1, Ordering::Relaxed)
                ));
                std::fs::create_dir_all(&path).unwrap();
                Self(path)
            }

            pub fn path(&self) -> &Path {
                &self.0
            }
        }

        impl Drop for Dir {
            fn drop(&mut self) {
                let _ = std::fs::remove_dir_all(&self.0);
            }
        }
    }
}

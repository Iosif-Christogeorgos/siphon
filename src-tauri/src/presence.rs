//! Whether a finished download's file is still where Siphon saved it, and,
//! when it isn't, whether it is gone or only out of reach: on a drive that
//! isn't connected or a network folder that can't be reached, where it may
//! well be once that is back.

use std::collections::HashMap;
use std::path::{Component, Path, PathBuf, Prefix};

use serde::Serialize;

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(tag = "state", rename_all = "snake_case")]
pub enum Presence {
    Here,
    /// Moved or deleted: the drive it was on is there, the file isn't.
    Gone,
    /// The drive (`E:`) or network folder (`\\nas\media`) it is on can't be reached.
    Unreachable {
        place: String,
        network: bool,
    },
}

/// Where a file's drive or network folder starts, and how to name it.
struct Root {
    path: PathBuf,
    place: String,
    network: bool,
}

fn root_of(path: &Path) -> Option<Root> {
    let Some(Component::Prefix(prefix)) = path.components().next() else {
        return None;
    };
    let (place, network) = match prefix.kind() {
        Prefix::Disk(letter) | Prefix::VerbatimDisk(letter) => {
            (format!("{}:", char::from(letter).to_ascii_uppercase()), false)
        }
        Prefix::UNC(server, share) | Prefix::VerbatimUNC(server, share) => (
            format!(r"\\{}\{}", server.to_string_lossy(), share.to_string_lossy()),
            true,
        ),
        _ => return None,
    };
    // `E:` becomes `E:\`, and `\\nas\media` becomes `\\nas\media\`.
    let mut path = prefix.as_os_str().to_os_string();
    path.push(r"\");
    Some(Root {
        path: PathBuf::from(path),
        place,
        network,
    })
}

/// Checks files, asking about each drive or network folder once: a network
/// folder that can't be reached takes seconds to say so, and two hundred
/// files on it would take minutes if each asked.
#[derive(Default)]
pub struct Checker {
    reachable: HashMap<PathBuf, bool>,
}

impl Checker {
    pub fn check(&mut self, path: &Path) -> Presence {
        if let Some(root) = root_of(path) {
            let reachable = *self
                .reachable
                .entry(root.path.clone())
                .or_insert_with(|| root.path.exists());
            if !reachable {
                return Presence::Unreachable {
                    place: root.place,
                    network: root.network,
                };
            }
        }
        if path.exists() {
            Presence::Here
        } else {
            Presence::Gone
        }
    }
}

/// What to tell someone who asked to open a file that isn't there.
pub fn missing_message(presence: &Presence) -> String {
    match presence {
        Presence::Unreachable { place, network: false } => {
            format!("Drive {place} isn't connected. Connect it to open this file.")
        }
        Presence::Unreachable { place, network: true } => {
            format!("Siphon can't reach {place}. Check the network connection to open this file.")
        }
        _ => "That file isn't there any more. It may have been moved or deleted.".to_string(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_file_that_is_there_is_here_and_one_deleted_is_gone() {
        let dir = std::env::temp_dir().join(format!("siphon-presence-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let file = dir.join("Clip.mp4");
        std::fs::write(&file, b"done").unwrap();

        let mut checker = Checker::default();
        assert_eq!(checker.check(&file), Presence::Here);
        std::fs::remove_file(&file).unwrap();
        assert_eq!(checker.check(&file), Presence::Gone);
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn a_file_on_a_drive_that_isnt_connected_is_out_of_reach() {
        // The last drive letter this PC doesn't have.
        let letter = ('D'..='Z')
            .rev()
            .find(|letter| !Path::new(&format!(r"{letter}:\")).exists())
            .expect("a free drive letter");
        let path = PathBuf::from(format!(r"{}:\Videos\Concert.mkv", letter.to_ascii_lowercase()));
        let presence = Checker::default().check(&path);
        assert_eq!(
            presence,
            Presence::Unreachable {
                place: format!("{letter}:"),
                network: false
            }
        );
        assert_eq!(
            missing_message(&presence),
            format!("Drive {letter}: isn't connected. Connect it to open this file.")
        );
    }

    #[test]
    fn a_network_folder_is_named_by_its_server_and_share() {
        let root = root_of(Path::new(r"\\nas\media\Films\Film.mkv")).unwrap();
        assert_eq!(root.place, r"\\nas\media");
        assert!(root.network);
        assert_eq!(root.path, PathBuf::from(r"\\nas\media\"));
        let disk = root_of(Path::new(r"d:\Downloads\Siphon\Clip.mp4")).unwrap();
        assert_eq!((disk.place.as_str(), disk.network), ("D:", false));
        assert_eq!(disk.path, PathBuf::from(r"d:\"));
    }
}

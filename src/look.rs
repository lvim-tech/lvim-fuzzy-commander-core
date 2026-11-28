//! What the commander colours, and with what — the one place. The terminal program (lvim-fuzzy-commander) draws with these functions, and
//! the Neovim plugin (lvim-commander) asks `lvim-commander-host meta` for the same tables as data, so a colour is chosen once.
//!
//! Colour NAMES (`"blue"`, `"orange"`, …) are the palette's; each tool turns a name into its own colour.

use serde_json::{Value, json};

use crate::fsx::{Entry, Kind};
use lvim_fuzzy_ui::listview;

/// The entry kinds, in the order they are tried: (name, the text of the `type` column, its colour).
pub const KINDS: [(&str, &str, &str); 5] =
    [("broken", "BRK", "red"), ("link", "LNK", "cyan"), ("dir", "DIR", "blue"), ("exec", "EXE", "green"), ("file", "FILE", "yellow")];

/// The kind of an entry: one of [`KINDS`] (its text and its colour).
pub fn kind_of(e: &Entry) -> (&'static str, &'static str, &'static str) {
    let name = if e.broken {
        "broken"
    } else if matches!(e.kind, Kind::Link | Kind::LinkDir) {
        "link"
    } else if e.is_dir() {
        "dir"
    } else if e.is_exec() {
        "exec"
    } else {
        "file"
    };
    KINDS.iter().copied().find(|k| k.0 == name).unwrap_or(KINDS[4])
}

/// The colour of the owner column: root, and every other user.
pub const OWNER_ROOT: &str = "red";
pub const OWNER: &str = "orange";
/// The colour of the group column.
pub const GROUP: &str = "teal";
/// The colour of the size column of a directory (its count of entries).
pub const DIR_SIZE: &str = "blue";
/// The colour of what is dim (a missing right, a size in bytes).
pub const DIM: &str = "comment";

/// The colour of a user.
pub fn owner_colour(uid: u32) -> &'static str {
    if uid == 0 { OWNER_ROOT } else { OWNER }
}

/// The colour of each character of `drwxr-xr-x`: by the character, and for the first one (the type) by its own table.
/// `(character, colour)`; the first character has [`PERM_TYPE`] besides.
pub const PERMS: [(char, &str); 8] =
    [('r', "yellow"), ('w', "red"), ('x', "green"), ('s', "magenta"), ('S', "magenta"), ('t', "magenta"), ('T', "magenta"), ('-', DIM)];
/// The colour of the first character (the type): `d` a directory, `l` a link, anything else the fallback.
pub const PERM_TYPE: [(char, &str); 2] = [('d', "blue"), ('l', "cyan")];
/// The colour of any other first character (a socket, a pipe, a device).
pub const PERM_TYPE_OTHER: &str = "orange";

/// The colour of character `ch` at position `i` (0-based) of a mode string; `None`: the text's own colour.
pub fn perm_colour(i: usize, ch: char) -> Option<&'static str> {
    if ch == '-' {
        return Some(DIM);
    }
    if i == 0
        && let Some((_, c)) = PERM_TYPE.iter().find(|(t, _)| *t == ch)
    {
        return Some(c);
    }
    if let Some((_, c)) = PERMS.iter().find(|(p, _)| *p == ch) {
        return Some(c);
    }
    (i == 0).then_some(PERM_TYPE_OTHER)
}

/// A column: its key in the terminal program, the name the Neovim plugin has always called it (`alias`), what it is, the colour of its
/// label in the columns dialog, and whether the terminal program shows it from the start.
pub struct Column {
    pub key: &'static str,
    pub alias: &'static str,
    pub info: &'static str,
    pub colour: &'static str,
    pub on: bool,
}

/// The columns, in the order they are drawn by default. `git` is the git plugin's (the terminal program has it as a plugin column).
pub const COLUMNS: [Column; 7] = [
    Column { key: "git", alias: "git", info: "git status (the index and the work tree) (plugin lvim-fuzzy-plugin-git)", colour: "purple", on: false },
    Column { key: "kind", alias: "type", info: "type (DIR · EXE · LNK · BRK · FILE)", colour: "blue", on: false },
    Column { key: "mode", alias: "perms", info: "permissions (rwxr-xr-x)", colour: "yellow", on: false },
    Column { key: "owner", alias: "owner", info: "owner", colour: "orange", on: false },
    Column { key: "group", alias: "group", info: "group", colour: "teal", on: false },
    Column { key: "size", alias: "size", info: "size (a directory: its entries, (23))", colour: "cyan", on: true },
    Column { key: "date", alias: "date", info: "date modified (deleted, in the trash)", colour: "purple", on: true },
];

/// Every table above as JSON, for a client that is not Rust (`lvim-commander-host meta`).
pub fn meta() -> Value {
    json!({
        "kinds": KINDS.iter().map(|(n, t, c)| json!({"name": n, "text": t, "colour": c})).collect::<Vec<_>>(),
        "owner": {"root": OWNER_ROOT, "other": OWNER},
        "group": GROUP,
        "dir_size": DIR_SIZE,
        "dim": DIM,
        "perms": {
            "chars": PERMS.iter().map(|(c, col)| (c.to_string(), json!(col))).collect::<serde_json::Map<_, _>>(),
            "type": PERM_TYPE.iter().map(|(c, col)| (c.to_string(), json!(col))).collect::<serde_json::Map<_, _>>(),
            "type_other": PERM_TYPE_OTHER,
        },
        "size": {
            "units": listview::SIZE.iter().map(|(u, c)| (u.to_string(), json!(c))).collect::<serde_json::Map<_, _>>(),
            "bytes": listview::SIZE_BYTES,
        },
        "age": {
            "steps": listview::AGE.iter().map(|(s, c)| json!([s, c])).collect::<Vec<_>>(),
            "older": listview::AGE_OLDER,
        },
        "columns": COLUMNS.iter().map(|c| json!({"key": c.key, "alias": c.alias, "info": c.info, "colour": c.colour})).collect::<Vec<_>>(),
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The permission string is coloured the way lvc has always drawn it.
    #[test]
    fn a_mode_string_has_its_colours() {
        let cols: Vec<_> = "drwxr-xr-x".chars().enumerate().map(|(i, c)| perm_colour(i, c)).collect();
        assert_eq!(cols[0], Some("blue"));
        assert_eq!(cols[1], Some("yellow"));
        assert_eq!(cols[2], Some("red"));
        assert_eq!(cols[3], Some("green"));
        assert_eq!(cols[4], Some("yellow"));
        assert_eq!(cols[5], Some(DIM));
        assert_eq!(perm_colour(0, 'l'), Some("cyan"));
        assert_eq!(perm_colour(0, 's'), Some("magenta"), "a socket's type letter is the special-bit colour in the table");
        assert_eq!(perm_colour(0, 'p'), Some("orange"));
        assert_eq!(perm_colour(3, 's'), Some("magenta"));
        assert_eq!(perm_colour(3, 'q'), None);
    }

    #[test]
    fn root_is_red_and_the_rest_orange() {
        assert_eq!(owner_colour(0), "red");
        assert_eq!(owner_colour(1000), "orange");
    }

    /// `meta` carries every table, and every colour in it is a palette name.
    #[test]
    fn meta_has_every_table_and_only_palette_names() {
        let m = meta();
        for k in ["kinds", "owner", "group", "dir_size", "dim", "perms", "size", "age", "columns"] {
            assert!(!m[k].is_null(), "{k}");
        }
        let palette = ["blue", "green", "yellow", "red", "orange", "teal", "purple", "magenta", "cyan", "comment"];
        fn walk(v: &Value, palette: &[&str], out: &mut Vec<String>) {
            match v {
                Value::String(s) if palette.contains(&s.as_str()) => out.push(s.clone()),
                Value::Array(a) => a.iter().for_each(|x| walk(x, palette, out)),
                Value::Object(o) => o.values().for_each(|x| walk(x, palette, out)),
                _ => {}
            }
        }
        let mut seen = Vec::new();
        walk(&m, &palette, &mut seen);
        assert!(seen.len() > 20, "{}", seen.len());
        for (_, _, c) in KINDS {
            assert!(palette.contains(&c));
        }
        for c in COLUMNS {
            assert!(palette.contains(&c.colour));
        }
        assert_eq!(m["age"]["steps"].as_array().unwrap().len(), 4);
    }
}

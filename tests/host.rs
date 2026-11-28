//! The helper process end to end: it is started, spoken to in JSON lines and its answers are read back.

use serde_json::{Value, json};
use std::io::{BufRead, BufReader, Write};
use std::process::{Command, Stdio};

fn host() -> std::process::Child {
    Command::new(env!("CARGO_BIN_EXE_lvim-commander-host")).stdin(Stdio::piped()).stdout(Stdio::piped()).spawn().unwrap()
}

/// Send `req`, read lines until the answer with its id (events are skipped), and return it.
fn ask(child: &mut std::process::Child, rd: &mut BufReader<std::process::ChildStdout>, req: Value) -> Value {
    let id = req["id"].clone();
    writeln!(child.stdin.as_mut().unwrap(), "{req}").unwrap();
    loop {
        let mut l = String::new();
        rd.read_line(&mut l).unwrap();
        let v: Value = serde_json::from_str(&l).unwrap();
        if v["id"] == id {
            return v;
        }
    }
}

#[test]
fn lists_makes_a_directory_and_takes_it_back() {
    let base = lvim_fuzzy_plugin::testutil::TempDir::new("lvim-commander-host-test", "t");
    std::fs::create_dir_all(&base).unwrap();
    std::fs::write(base.join("one.txt"), "1").unwrap();
    let mut c = host();
    let mut rd = BufReader::new(c.stdout.take().unwrap());

    let r = ask(&mut c, &mut rd, json!({"id": 1, "method": "list", "params": {"dir": base.to_path_buf()}}));
    assert_eq!(r["result"][0]["name"], "one.txt");
    assert_eq!(r["result"][0]["kind"], "file");

    let made = base.join("new");
    let r = ask(&mut c, &mut rd, json!({"id": 2, "method": "mkdir", "params": {"path": made}}));
    assert!(made.is_dir());
    let undo = r["result"]["undo"].clone();
    let r = ask(&mut c, &mut rd, json!({"id": 3, "method": "undo", "params": {"undo": undo}}));
    assert!(r["result"]["errors"].as_array().unwrap().is_empty());
    assert!(!made.exists());

    let r = ask(&mut c, &mut rd, json!({"id": 4, "method": "nope"}));
    assert!(r["error"].as_str().unwrap().contains("no such method"));
    let _ = writeln!(c.stdin.as_mut().unwrap(), "{}", json!({"method": "quit"}));
    let _ = c.wait();
    let _ = std::fs::remove_dir_all(&base);
}

/// `meta` carries the colour tables, `start` copies, and a name that does not exist fails as an answer.
#[test]
fn meta_and_a_copy_job() {
    let base = lvim_fuzzy_plugin::testutil::TempDir::new("lvim-commander-host-copy", "t");
    std::fs::create_dir_all(base.join("dst")).unwrap();
    std::fs::write(base.join("a.txt"), "data").unwrap();
    let mut c = host();
    let mut rd = BufReader::new(c.stdout.take().unwrap());

    let r = ask(&mut c, &mut rd, json!({"id": 1, "method": "meta"}));
    assert_eq!(r["result"]["kinds"][0]["name"], "broken");
    assert!(r["result"]["columns"].as_array().unwrap().len() >= 6);

    let r = ask(&mut c, &mut rd, json!({"id": 2, "method": "start", "params": {"kind": "copy", "sources": [base.join("a.txt")], "dest": base.join("dst")}}));
    assert!(r["result"]["job"].is_u64(), "{r}");
    // (the `done` event may come before the answer is read: the file is what is waited for)
    let t = std::time::Instant::now();
    while !base.join("dst/a.txt").exists() && t.elapsed() < std::time::Duration::from_secs(5) {
        std::thread::sleep(std::time::Duration::from_millis(20));
    }
    assert_eq!(std::fs::read(base.join("dst/a.txt")).unwrap(), b"data");

    let r = ask(&mut c, &mut rd, json!({"id": 3, "method": "list", "params": {"dir": base.join("missing")}}));
    assert!(r["error"].is_string(), "{r}");
    let _ = writeln!(c.stdin.as_mut().unwrap(), "{}", json!({"method": "quit"}));
    let _ = c.wait();
    let _ = std::fs::remove_dir_all(&base);
}

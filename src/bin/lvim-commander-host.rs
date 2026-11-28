//! `lvim-commander-host`: the commander's core served over stdin / stdout, one JSON object a line. It is how the Neovim plugin
//! (lvim-commander) lists directories, runs file operations and reaches the trash with no native library: the plugin only draws.
//!
//! ```text
//! → {"id":1,"method":"list","params":{"dir":"/a","hidden":false,"sort":"name","reverse":false}}
//!                                    ← {"id":1,"result":[{"name","kind","size","mtime","mode","uid","gid","target","broken"}]}
//! → {"id":2,"method":"start","params":{"kind":"copy|move|trash|delete","sources":[..],"dest":"/b","mask":"*.txt"}}
//!                                    ← {"id":2,"result":{"job":7}}   then events (below)
//! → {"id":3,"method":"answer","params":{"job":7,"conflict":"overwrite|skip|rename|cancel","all":false}}
//! → {"id":4,"method":"cancel","params":{"job":7}}
//! → {"id":5,"method":"mkdir","params":{"path":"/a/new"}}            ← {"id":5,"result":{"undo":[..]}}
//! → {"id":6,"method":"rename","params":{"from":"/a/x","to":"/a/y"}} ← {"id":6,"result":{"undo":[..]}}
//! → {"id":7,"method":"undo","params":{"undo":[..]}}                 (undo entries are what `done` / mkdir / rename returned)
//! → {"id":8,"method":"size","params":{"paths":[..]}}                ← {"id":8,"result":12345}
//! → {"id":9,"method":"trash.list"} / "trash.restore" {item,to?} / "trash.purge" {item}
//! → {"method":"quit"}
//!                                    ← {"event":"progress","job":7,"done":10,"total":100,"file":"a"}
//!                                    ← {"event":"ask","job":7,"target":"/b/a"}     (answer with `answer`)
//!                                    ← {"event":"done","job":7,"count":1,"errors":[],"undo":[..]}
//! ```
//! An undo entry: `{"type":"moved","from","to"}`, `{"type":"trashed","trash","name","original","deleted"}` or `{"type":"created","path"}`.

use lvim_fuzzy_commander_core::ops::{self, Conflict, JobKind, Report, Undo};
use lvim_fuzzy_commander_core::{fsx, trash};
use serde_json::{Value, json};
use std::collections::HashMap;
use std::io::{BufRead, Write};
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::Sender;
use std::sync::{Arc, Mutex};

type Out = Arc<Mutex<std::io::Stdout>>;
type Answers = Arc<Mutex<HashMap<u64, Sender<(Conflict, bool)>>>>;
type Cancels = Arc<Mutex<HashMap<u64, Arc<AtomicBool>>>>;

fn send(out: &Out, v: Value) {
    let mut o = out.lock().unwrap();
    let _ = writeln!(o, "{v}");
    let _ = o.flush();
}

fn paths(v: &Value) -> Vec<PathBuf> {
    v.as_array().map(|a| a.iter().filter_map(|x| x.as_str().map(PathBuf::from)).collect()).unwrap_or_default()
}

fn dir_counts() -> &'static fsx::DirCounts {
    static C: std::sync::OnceLock<fsx::DirCounts> = std::sync::OnceLock::new();
    C.get_or_init(Default::default)
}

fn entry_json(e: &fsx::Entry, dir: &std::path::Path) -> Value {
    // a directory carries how many entries it holds (the size column shows `(23)` for it), counted again only when it changed
    let count = if e.is_dir() { fsx::dir_count(dir_counts(), &dir.join(&e.name), e.mtime) } else { None };
    json!({
        "count": count,
        "name": e.name,
        "kind": format!("{:?}", e.kind).to_lowercase(),
        "dir": e.is_dir(),
        "size": e.size,
        "mtime": e.mtime,
        "mode": e.mode,
        "uid": e.uid,
        "gid": e.gid,
        "target": e.target,
        "broken": e.broken,
    })
}

fn trash_json(it: &trash::Item) -> Value {
    json!({"trash": it.trash, "name": it.name, "original": it.original, "deleted": it.deleted})
}

fn trash_of(v: &Value) -> Option<trash::Item> {
    Some(trash::Item {
        trash: PathBuf::from(v["trash"].as_str()?),
        name: v["name"].as_str()?.to_string(),
        original: PathBuf::from(v["original"].as_str()?),
        deleted: v["deleted"].as_str().unwrap_or("").to_string(),
    })
}

fn undo_json(u: &Undo) -> Value {
    match u {
        Undo::Moved { from, to } => json!({"type": "moved", "from": from, "to": to}),
        Undo::Trashed(it) => {
            let mut v = trash_json(it);
            v["type"] = json!("trashed");
            v
        }
        Undo::Created(p) => json!({"type": "created", "path": p}),
    }
}

fn undo_of(v: &Value) -> Option<Undo> {
    Some(match v["type"].as_str()? {
        "moved" => Undo::Moved { from: PathBuf::from(v["from"].as_str()?), to: PathBuf::from(v["to"].as_str()?) },
        "trashed" => Undo::Trashed(trash_of(v)?),
        "created" => Undo::Created(PathBuf::from(v["path"].as_str()?)),
        _ => return None,
    })
}

/// Take one undo entry back (what the commander's Ctrl-z does).
fn apply_undo(u: &Undo) -> Result<(), String> {
    match u {
        Undo::Moved { from, to } => ops::move_path(to, from, &mut |_| true).map_err(|e| e.to_string()),
        Undo::Trashed(it) => trash::restore(it, None).map(|_| ()).map_err(|e| e.to_string()),
        // a copy or a new directory is taken back by trashing it, never by deleting it for good
        Undo::Created(p) => trash::trash(p).map(|_| ()).map_err(|e| e.to_string()),
    }
}

fn kind_of(s: &str) -> Option<JobKind> {
    Some(match s {
        "copy" => JobKind::Copy,
        "move" => JobKind::Move,
        "trash" => JobKind::Trash,
        "delete" => JobKind::Delete,
        _ => return None,
    })
}

fn sort_of(s: Option<&str>) -> fsx::Sort {
    match s {
        Some("ext") => fsx::Sort::Ext,
        Some("size") => fsx::Sort::Size,
        Some("time") => fsx::Sort::Time,
        _ => fsx::Sort::Name,
    }
}

fn conflict_of(s: &str) -> Conflict {
    match s {
        "overwrite" => Conflict::Overwrite,
        "skip" => Conflict::Skip,
        "rename" => Conflict::Rename,
        _ => Conflict::Cancel,
    }
}

/// Run a job's reports out as events and return its number.
fn forward(job: ops::Job, out: &Out, answers: &Answers, cancels: &Cancels, next_job: &mut u64) -> u64 {
    *next_job += 1;
    let id = *next_job;
    cancels.lock().unwrap().insert(id, job.cancel.clone());
    let (out, answers, cancels) = (out.clone(), answers.clone(), cancels.clone());
    std::thread::spawn(move || {
        for r in job.rx.iter() {
            match r {
                Report::Progress { done, total, file } => send(&out, json!({"event": "progress", "job": id, "done": done, "total": total, "file": file})),
                Report::Ask { target, answer } => {
                    answers.lock().unwrap().insert(id, answer);
                    send(&out, json!({"event": "ask", "job": id, "target": target}));
                }
                Report::Done { count, errors, undo } => {
                    answers.lock().unwrap().remove(&id);
                    cancels.lock().unwrap().remove(&id);
                    let undo: Vec<Value> = undo.iter().map(undo_json).collect();
                    send(&out, json!({"event": "done", "job": id, "count": count, "errors": errors, "undo": undo}));
                }
            }
        }
    });
    id
}

fn call(method: &str, p: &Value, out: &Out, answers: &Answers, cancels: &Cancels, next_job: &mut u64) -> Result<Value, String> {
    match method {
        // what the commander colours, with what: the tables of `look` (the terminal program draws with the same ones)
        "meta" => Ok(lvim_fuzzy_commander_core::look::meta()),
        "list" => {
            let dir = p["dir"].as_str().ok_or("no `dir`")?;
            let hidden = p["hidden"].as_bool().unwrap_or(false);
            let rev = p["reverse"].as_bool().unwrap_or(false);
            let list = fsx::list_dir(std::path::Path::new(dir), hidden, sort_of(p["sort"].as_str()), rev).map_err(|e| format!("{dir}: {e}"))?;
            Ok(Value::Array(list.iter().map(|e| entry_json(e, std::path::Path::new(dir))).collect()))
        }
        "size" => Ok(json!(paths(&p["paths"]).iter().map(|x| ops::tree_size(x)).sum::<u64>())),
        "start" => {
            let kind = kind_of(p["kind"].as_str().unwrap_or("")).ok_or("unknown `kind` (copy, move, trash, delete)")?;
            let sources = paths(&p["sources"]);
            if sources.is_empty() {
                return Err("no `sources`".into());
            }
            let dest = p["dest"].as_str().map(PathBuf::from);
            let mask = p["mask"].as_str().map(str::to_string);
            let job = ops::start(kind, sources, dest, mask);
            let id = forward(job, out, answers, cancels, next_job);
            Ok(json!({"job": id}))
        }
        "archive" => {
            let name = p["name"].as_str().ok_or("no `name`")?;
            Ok(match lvim_fuzzy_ui::archive::format(name) {
                Some(_) => json!({"archive": true, "stem": lvim_fuzzy_ui::archive::stem(name)}),
                None => json!({"archive": false}),
            })
        }
        "extract" => {
            let archive = PathBuf::from(p["archive"].as_str().ok_or("no `archive`")?);
            let dest = PathBuf::from(p["dest"].as_str().ok_or("no `dest`")?);
            let cmd = lvim_fuzzy_ui::archive::extract_cmd(&archive, &dest).ok_or("not an archive")?;
            let label = archive.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default();
            let job = ops::start_command(JobKind::Extract, cmd, label, Some(dest));
            Ok(json!({"job": forward(job, out, answers, cancels, next_job)}))
        }
        "compress" => {
            let dir = PathBuf::from(p["dir"].as_str().ok_or("no `dir`")?);
            let names: Vec<String> = p["names"].as_array().map(|a| a.iter().filter_map(|x| x.as_str().map(str::to_string)).collect()).unwrap_or_default();
            let out_path = PathBuf::from(p["out"].as_str().ok_or("no `out`")?);
            let cmd = lvim_fuzzy_ui::archive::compress_cmd(&dir, &names, &out_path)?;
            let label = out_path.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default();
            let job = ops::start_command(JobKind::Compress, cmd, label, Some(out_path));
            Ok(json!({"job": forward(job, out, answers, cancels, next_job)}))
        }
        "answer" => {
            let id = p["job"].as_u64().ok_or("no `job`")?;
            let c = conflict_of(p["conflict"].as_str().unwrap_or("cancel"));
            let all = p["all"].as_bool().unwrap_or(false);
            match answers.lock().unwrap().remove(&id) {
                Some(tx) => {
                    let _ = tx.send((c, all));
                    Ok(Value::Null)
                }
                None => Err("that job asks nothing".into()),
            }
        }
        "cancel" => {
            let id = p["job"].as_u64().ok_or("no `job`")?;
            if let Some(c) = cancels.lock().unwrap().get(&id) {
                c.store(true, Ordering::SeqCst);
            }
            Ok(Value::Null)
        }
        "mkdir" => {
            let path = PathBuf::from(p["path"].as_str().ok_or("no `path`")?);
            std::fs::create_dir_all(&path).map_err(|e| format!("{}: {e}", path.display()))?;
            Ok(json!({"undo": [undo_json(&Undo::Created(path))]}))
        }
        "rename" => {
            let from = PathBuf::from(p["from"].as_str().ok_or("no `from`")?);
            let to = PathBuf::from(p["to"].as_str().ok_or("no `to`")?);
            if to.exists() {
                return Err(format!("{} exists", to.display()));
            }
            ops::move_path(&from, &to, &mut |_| true).map_err(|e| e.to_string())?;
            Ok(json!({"undo": [undo_json(&Undo::Moved { from, to })]}))
        }
        "undo" => {
            let list: Vec<Undo> = p["undo"].as_array().map(|a| a.iter().filter_map(undo_of).collect()).unwrap_or_default();
            // the last thing done is taken back first
            let mut errors = Vec::new();
            for u in list.iter().rev() {
                if let Err(e) = apply_undo(u) {
                    errors.push(e);
                }
            }
            Ok(json!({"errors": errors}))
        }
        "trash.list" => Ok(Value::Array(trash::list().iter().map(trash_json).collect())),
        "trash.restore" => {
            let it = trash_of(&p["item"]).ok_or("bad `item`")?;
            let to = p["to"].as_str().map(PathBuf::from);
            let at = trash::restore(&it, to.as_deref()).map_err(|e| e.to_string())?;
            Ok(json!({"path": at}))
        }
        "trash.purge" => {
            let it = trash_of(&p["item"]).ok_or("bad `item`")?;
            trash::purge(&it).map_err(|e| e.to_string())?;
            Ok(Value::Null)
        }
        m => Err(format!("no such method: {m}")),
    }
}

fn main() {
    let out: Out = Arc::new(Mutex::new(std::io::stdout()));
    let answers: Answers = Arc::new(Mutex::new(HashMap::new()));
    let cancels: Cancels = Arc::new(Mutex::new(HashMap::new()));
    let mut next_job = 0u64;
    for line in std::io::stdin().lock().lines() {
        let Ok(line) = line else { break };
        let Ok(req) = serde_json::from_str::<Value>(&line) else { continue };
        let Some(method) = req["method"].as_str() else { continue };
        if method == "quit" {
            break;
        }
        let id = req["id"].clone();
        let reply = match call(method, &req["params"], &out, &answers, &cancels, &mut next_job) {
            Ok(r) => json!({"id": id, "result": r}),
            Err(e) => json!({"id": id, "error": e}),
        };
        send(&out, reply);
    }
}

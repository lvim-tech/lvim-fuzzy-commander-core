# lvim-fuzzy-commander-core

The core of the lvim commander: directory listing, file operations (copy, move, delete with undo, archives) and the trash.
It is shared by the terminal program [lvim-fuzzy-commander](https://github.com/lvim-tech/lvim-fuzzy-commander) (`lvc`) and the
Neovim plugin [lvim-commander](https://github.com/lvim-tech/lvim-commander), so both behave the same.

- `src/` — the library (`fsx`, `ops`, `panel`, `trash`).
- `src/bin/lvim-commander-host.rs` — a helper that speaks JSON lines on stdin / stdout (list, start / answer / cancel a job,
  mkdir, rename, undo, size, archive, extract, compress, trash). The Neovim plugin runs it as a job; there is no native library.

```sh
cargo build --release
cargo test --release
```

Licensed under the BSD 3-Clause License.

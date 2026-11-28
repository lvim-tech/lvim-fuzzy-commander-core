//! The commander's core: what a two-panel file manager does apart from drawing it. Listing and sorting a directory (`fsx`,
//! `panel`), the file operations with their undo (`ops`) and the trash (`trash`). The terminal program (lvim-fuzzy-commander) and
//! the Neovim plugin (lvim-commander) both stand on it, so nothing here is written twice.

pub mod fsx;
pub mod look;
pub mod ops;
pub mod panel;
pub mod trash;

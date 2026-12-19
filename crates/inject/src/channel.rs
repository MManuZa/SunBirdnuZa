//! Discord's own Stable, PTB and Canary installs on Windows, shared by the
//! launcher, `crates/loader` and `crates/runtime-desktop` (which include this
//! file), so all three pick the same install and the same Sunbird home.
//!
//! Discord's updater unpacks each build into `<root>\phoenix-<version>` beside
//! `<root>\Update.exe`. Phoenix keeps that install's data in `<root>\phoenix`
//! (it sets `LIBDISCORD_DATA_DIR` there when unset), and newer builds in
//! `<root>-PhoenixData` beside it.

use std::path::{
   Path,
   PathBuf,
};

/// Prefix of the build folders Discord's updater unpacks.
const BUILD_PREFIX: &str = "phoenix-";

/// The version in a build folder's name, `phoenix-2.0.101223`.
pub fn build_version(name: &str) -> Option<Vec<u32>> {
   name
      .strip_prefix(BUILD_PREFIX)?
      .split('.')
      .map(|part| part.parse().ok())
      .collect()
}

/// The channel install holding `build` when Discord's updater manages it.
/// The versioned name and the updater beside it mark one, so a lone folder
/// named like a build is not one.
pub fn root(build: &Path) -> Option<&Path> {
   build_version(build.file_name()?.to_str()?)?;
   build
      .parent()
      .filter(|root| root.join("Update.exe").is_file())
}

/// Whether `dir` holds Phoenix's own runtime state (rather than only a stale
/// `sunbird` folder left behind after Discord moved its data directory).
fn has_phoenix_data(dir: &Path) -> bool {
   dir.join("accounts").is_dir()
      || dir.join("store").is_dir()
      || dir.join("app.lock").is_file()
}

/// Phoenix's data folder for `build`, the parent of Sunbird's home. Some
/// builds move `<root>\phoenix` into `<root>-PhoenixData`, while newer builds
/// (2.0.101989+) move it back to `<root>\phoenix` and may leave a stale
/// `sunbird` folder behind in `<root>-PhoenixData`.
pub fn data_dir(build: &Path) -> Option<PathBuf> {
   let root = root(build)?;
   let phoenix = root.join("phoenix");
   let mut name = root.file_name()?.to_os_string();
   name.push("-PhoenixData");
   let moved = root.with_file_name(name);
   let phoenix_live = has_phoenix_data(&phoenix);
   let moved_live = has_phoenix_data(&moved);
   if phoenix_live && !moved_live {
      return Some(phoenix);
   }
   if moved_live && !phoenix_live {
      return Some(moved);
   }
   if phoenix_live && moved_live {
      let mtime = |p: &Path| {
         p.join("app.lock")
            .metadata()
            .and_then(|m| m.modified())
            .ok()
      };
      return Some(if mtime(&moved) > mtime(&phoenix) { moved } else { phoenix });
   }
   Some(if moved.is_dir() && !phoenix.is_dir() { moved } else { phoenix })
}

//! Modules: files that Limine loads into memory next to the kernel.
//!
//! Each one is a file in `boot/modules/` and an entry in the Limine
//! configuration. The boot directory and the ISO image use the same code.

use std::collections::HashSet;
use std::fs;
use std::path::Path;

use crate::{LIMINE_CONF, io_error};

/// A file for the kernel.
#[derive(Clone, Copy, Debug)]
pub struct Module {
    /// The file name, by which the kernel knows the module.
    pub name: &'static str,
    /// Makes the contents of the file.
    pub contents: fn() -> Vec<u8>,
}

/// The modules of the Ferux kernel. It needs none yet.
pub const KERNEL: &[Module] = &[];

/// The most bytes in a name. The kernel refuses modules with longer names.
const NAME_LIMIT: usize = 64;

/// Writes the Limine configuration to the file `conf`, and the files of
/// `modules` to `boot/modules/` in `root`, the folder that becomes the boot
/// drive.
pub fn add(root: &Path, conf: &Path, modules: &[Module]) -> Result<(), String> {
    let text = configuration(modules)?;
    fs::write(conf, text).map_err(|e| io_error("write", conf, &e))?;
    if modules.is_empty() {
        return Ok(());
    }
    let dir = root.join("boot").join("modules");
    fs::create_dir_all(&dir).map_err(|e| io_error("create", &dir, &e))?;
    for module in modules {
        let file = dir.join(module.name);
        fs::write(&file, (module.contents)()).map_err(|e| io_error("write", &file, &e))?;
    }
    Ok(())
}

/// Returns the Limine configuration with an entry for each module.
fn configuration(modules: &[Module]) -> Result<String, String> {
    let mut text = LIMINE_CONF.to_string();
    let mut names = HashSet::new();
    for Module { name, .. } in modules {
        check_name(name)?;
        if !names.insert(name) {
            return Err(format!("two modules have the name `{name}`"));
        }
        text.push_str(&format!("    module_path: boot():/boot/modules/{name}\n"));
    }
    Ok(text)
}

/// Checks that a name means the same in the Limine configuration, on every
/// file system and in the kernel. FAT does not tell capital letters from
/// small ones, so there are only small ones.
fn check_name(name: &str) -> Result<(), String> {
    let is_allowed =
        |b: u8| b.is_ascii_lowercase() || b.is_ascii_digit() || matches!(b, b'-' | b'_' | b'.');
    if name.starts_with(|c: char| c.is_ascii_alphanumeric())
        && !name.ends_with('.')
        && name.len() <= NAME_LIMIT
        && name.bytes().all(is_allowed)
    {
        Ok(())
    } else {
        Err(format!("`{name}` cannot be the name of a module"))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn module(name: &'static str) -> Module {
        Module {
            name,
            contents: Vec::new,
        }
    }

    #[test]
    fn without_modules_the_configuration_stays_the_same() {
        assert_eq!(configuration(&[]).as_deref(), Ok(LIMINE_CONF));
    }

    #[test]
    fn modules_belong_to_the_entry_of_the_kernel() {
        let text = configuration(&[module("b"), module("a.elf")]).unwrap();
        let entry = text.split_once("/Ferux\n").unwrap().1;
        let expected = "    protocol: limine
    path: boot():/boot/ferux
    module_path: boot():/boot/modules/b
    module_path: boot():/boot/modules/a.elf
";
        assert_eq!(entry, expected);
    }

    #[test]
    fn names_that_could_mean_something_else_are_refused() {
        let longest = "a".repeat(NAME_LIMIT);
        for name in ["a", "init.elf", "0-1_2", &longest] {
            assert_eq!(check_name(name), Ok(()), "{name}");
        }
        let too_long = "a".repeat(NAME_LIMIT + 1);
        for name in [
            "", ".", "..", ".a", "a.", "A", "a b", "a/b", "a\\b", "a\nb", "a#b", "\u{e9}",
            &too_long,
        ] {
            assert!(check_name(name).is_err(), "{name:?}");
        }
        assert!(configuration(&[module("a/b")]).is_err());
        assert!(configuration(&[module("a"), module("b"), module("a")]).is_err());
    }

    /// Cargo gives unit tests no folder of their own, so this one uses the
    /// target directory, like the build.
    #[test]
    fn files_and_configuration_are_written() {
        let root = crate::Layout::new().target.join("module-test");
        let _ = fs::remove_dir_all(&root);
        fs::create_dir_all(&root).unwrap();
        let conf = root.join("limine.conf");

        add(&root, &conf, &[]).unwrap();
        assert_eq!(fs::read_to_string(&conf).unwrap(), LIMINE_CONF);
        assert!(!root.join("boot").exists(), "no folder without modules");

        let file = Module {
            name: "file",
            contents: || vec![1, 2, 3],
        };
        add(&root, &conf, &[module("empty"), file]).unwrap();
        let dir = root.join("boot").join("modules");
        assert_eq!(fs::read(dir.join("empty")).unwrap(), []);
        assert_eq!(fs::read(dir.join("file")).unwrap(), [1, 2, 3]);
        assert!(fs::read_to_string(&conf).unwrap().ends_with("/file\n"));
        fs::remove_dir_all(&root).unwrap();
    }
}

//! Variables, positional parameters and the special parameters.

use crate::ast::Bytes;
use crate::lexer::is_name;
use std::collections::BTreeMap;
use std::ffi::CString;
use std::os::unix::ffi::OsStringExt;

#[derive(Clone)]
pub struct Var {
    /// `None` after `export x` for a name that has no value yet.
    value: Option<Bytes>,
    exported: bool,
}

/// The shell keeps its own table instead of using `std::env::set_var`, which
/// is unsafe and cannot represent variables that are not exported.
#[derive(Clone)]
pub struct Env {
    vars: BTreeMap<Bytes, Var>,
    /// `$?`
    pub status: i32,
    /// `$0`, then `$1`, `$2`, ...
    pub args: Vec<Bytes>,
    /// `$!`
    pub last_background: Option<i32>,
    /// `$$`: the main shell's pid, also in a forked subshell.
    pub pid: u32,
}

impl Env {
    pub fn from_process(args: Vec<Bytes>) -> Env {
        let vars = std::env::vars_os()
            .map(|(k, v)| {
                let value = Some(v.into_vec());
                let exported = true;
                (k.into_vec(), Var { value, exported })
            })
            .collect();
        Env {
            vars,
            status: 0,
            args,
            last_background: None,
            pid: std::process::id(),
        }
    }

    pub fn get(&self, name: &[u8]) -> Option<&[u8]> {
        self.vars.get(name)?.value.as_deref()
    }

    /// Assigns a variable, keeping its exported flag.
    pub fn set(&mut self, name: &[u8], value: Bytes) {
        let exported = self.vars.get(name).is_some_and(|v| v.exported);
        let value = Some(value);
        self.vars.insert(name.to_vec(), Var { value, exported });
    }

    pub fn export(&mut self, name: &[u8]) {
        let var = self.vars.entry(name.to_vec()).or_insert(Var {
            value: None,
            exported: true,
        });
        var.exported = true;
    }

    pub fn unset(&mut self, name: &[u8]) {
        self.vars.remove(name);
    }

    /// Copies a variable so that `restore` can undo `NAME=value builtin`.
    pub fn save(&self, name: &[u8]) -> Option<Var> {
        self.vars.get(name).cloned()
    }

    pub fn restore(&mut self, name: &[u8], var: Option<Var>) {
        match var {
            Some(var) => self.vars.insert(name.to_vec(), var),
            None => self.vars.remove(name),
        };
    }

    /// Exported names and their values, if they have any.
    pub fn exported(&self) -> impl Iterator<Item = (&[u8], Option<&[u8]>)> {
        let exported = self.vars.iter().filter(|(_, var)| var.exported);
        exported.map(|(name, var)| (name.as_slice(), var.value.as_deref()))
    }

    /// The environment block for `execve`.
    pub fn envp(&self) -> Vec<CString> {
        self.exported()
            .filter_map(|(k, v)| CString::new([k, b"=", v?].concat()).ok())
            .collect()
    }
}

/// Splits `NAME=value` or `NAME`, as used by `export`.
pub fn split_assignment(arg: &[u8]) -> Option<(&[u8], Option<&[u8]>)> {
    let (name, value) = match arg.iter().position(|&c| c == b'=') {
        Some(eq) => (&arg[..eq], Some(&arg[eq + 1..])),
        None => (arg, None),
    };
    is_name(name).then_some((name, value))
}

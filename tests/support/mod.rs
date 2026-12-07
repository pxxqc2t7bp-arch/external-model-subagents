use std::{
    env,
    ffi::{OsStr, OsString},
};

pub struct EnvVar(&'static str, Option<OsString>);

impl EnvVar {
    pub fn set(key: &'static str, value: impl AsRef<OsStr>) -> Self {
        let previous = env::var_os(key);
        env::set_var(key, value);
        Self(key, previous)
    }
}

impl Drop for EnvVar {
    fn drop(&mut self) {
        match &self.1 {
            Some(value) => env::set_var(self.0, value),
            None => env::remove_var(self.0),
        }
    }
}

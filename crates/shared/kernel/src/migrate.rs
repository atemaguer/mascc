//! Per-component migrations. Each component (the kernel itself, the board, ...) declares its versions 1..=n; the
//! store records the version reached per component (SQLite: the table `kernel_component`, not `PRAGMA user_version`,
//! which stays free for the file's owner). Opening a store whose component is newer than the build is refused.
//!
//! A migration step runs on a backend-specific context `C`: a [`rusqlite::Connection`] inside the migration's write
//! transaction for SQLite, the [`crate::memory::MemoryStore`] for the in-memory backend, a `postgres::PgMigration` (the
//! connection inside the migration's transaction) for Postgres. A component that keeps its
//! data in the kernel's tables needs steps only when it rewrites data.

use crate::{Error, Result};

type Step<C> = Box<dyn Fn(&C) -> Result<()> + Send + Sync>;

/// One version of a component.
pub struct Migration<C: ?Sized> {
    pub version: u32,
    pub name: String,
    pub up: Step<C>,
}

/// A component and its migrations, in version order from 1.
pub struct Component<C: ?Sized> {
    pub name: String,
    pub migrations: Vec<Migration<C>>,
}

impl<C: ?Sized> Component<C> {
    pub fn new(name: impl Into<String>) -> Component<C> {
        Component { name: name.into(), migrations: vec![] }
    }

    /// Add the next version.
    pub fn migration(mut self, name: impl Into<String>, up: impl Fn(&C) -> Result<()> + Send + Sync + 'static) -> Component<C> {
        let version = self.migrations.len() as u32 + 1;
        self.migrations.push(Migration { version, name: name.into(), up: Box::new(up) });
        self
    }

    /// The version this build brings the component to.
    pub fn latest(&self) -> u32 {
        self.migrations.last().map(|m| m.version).unwrap_or(0)
    }

    /// Check the declaration: a name of `[a-z0-9_.-]`, versions 1..=n in order.
    pub fn validate(&self) -> Result<()> {
        let ok_name = !self.name.is_empty()
            && self.name.len() <= 64
            && self.name.bytes().all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || matches!(b, b'_' | b'.' | b'-'));
        if !ok_name {
            return Err(Error::Invalid(format!("component name {:?}: use [a-z0-9_.-], at most 64", self.name)));
        }
        for (i, m) in self.migrations.iter().enumerate() {
            if m.version != i as u32 + 1 {
                return Err(Error::Invalid(format!("component {}: migration {} has version {}, expected {}", self.name, m.name, m.version, i + 1)));
            }
        }
        Ok(())
    }

    /// The migrations to run from `current`. [`Error::NewerComponent`] if the store is ahead of this build.
    pub fn pending(&self, current: u32) -> Result<&[Migration<C>]> {
        let latest = self.latest();
        if current > latest {
            return Err(Error::NewerComponent { component: self.name.clone(), version: current, known: latest });
        }
        Ok(&self.migrations[current as usize..])
    }
}

/// What a migration run did.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Migrated {
    pub component: String,
    pub from: u32,
    pub to: u32,
}

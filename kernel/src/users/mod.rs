// User Management System — система пользователей Vibra OS
//
// Поддерживает: uid/gid, домашние директории, аутентификация.
// Пока упрощённая реализация без шифрования паролей.

use alloc::string::String;
use alloc::vec::Vec;
use spin::Mutex;

/// Пользователь системы
#[derive(Clone)]
pub struct User {
    pub uid: u32,
    pub gid: u32,
    pub name: String,
    pub description: String,
    pub home: String,
    pub shell: String,
    pub password_hash: u64, // Простой хеш (для demo)
}

impl User {
    pub fn new(uid: u32, gid: u32, name: &str, home: &str, shell: &str) -> Self {
        Self {
            uid,
            gid,
            name: String::from(name),
            description: String::from(name),
            home: String::from(home),
            shell: String::from(shell),
            password_hash: 0, // Нет пароля по умолчанию
        }
    }
}

/// Текущая сессия пользователя
#[derive(Clone)]
pub struct Session {
    pub uid: u32,
    pub gid: u32,
    pub username: String,
    pub home: String,
}

static USERS: Mutex<Vec<User>> = Mutex::new(Vec::new());
static CURRENT_SESSION: Mutex<Option<Session>> = Mutex::new(None);

/// Инициализация системы пользователей
pub fn init() {
    // Создаём стандартных пользователей
    let mut users = USERS.lock();
    users.push(User::new(0, 0, "root", "/home/root", "/bin/sh"));
    users.push(User::new(1000, 1000, "user", "/home/user", "/bin/sh"));

    // Устанавливаем текущую сессию (root)
    *CURRENT_SESSION.lock() = Some(Session {
        uid: 0,
        gid: 0,
        username: String::from("root"),
        home: String::from("/home/root"),
    });

    crate::println!("[USER] User system initialized (root, user)");
}

/// Получить текущего пользователя
pub fn current_user() -> Session {
    CURRENT_SESSION.lock().clone().unwrap_or_else(|| Session {
        uid: 0,
        gid: 0,
        username: String::from("root"),
        home: String::from("/home/root"),
    })
}

/// Получить uid текущего пользователя
pub fn current_uid() -> u32 {
    current_user().uid
}

/// Получить имя текущего пользователя
pub fn current_username() -> String {
    current_user().username
}

/// Переключить пользователя (su)
pub fn switch_user(username: &str) -> Result<(), &'static str> {
    let users = USERS.lock();
    for user in users.iter() {
        if user.name == username {
            *CURRENT_SESSION.lock() = Some(Session {
                uid: user.uid,
                gid: user.gid,
                username: user.name.clone(),
                home: user.home.clone(),
            });
            return Ok(());
        }
    }
    Err("user not found")
}

/// Проверить пароль (упрощённо — всегда OK для demo)
pub fn check_password(_username: &str, _password: &str) -> bool {
    // В демо-режиме все пароли принимаются
    true
}

/// Получить информацию о пользователе по uid
pub fn get_user_by_uid(uid: u32) -> Option<User> {
    let users = USERS.lock();
    for user in users.iter() {
        if user.uid == uid {
            return Some(user.clone());
        }
    }
    None
}

/// Получить список всех пользователей
pub fn list_users() -> Vec<User> {
    USERS.lock().clone()
}

/// Update existing local account metadata without creating identities or
/// changing credentials, UID or GID. Validate the complete file first.
pub(crate) fn replace_metadata(entries: &[crate::fs::system_config::Account]) -> Result<(), &'static str> {
    let mut users = USERS.lock();
    update_metadata(&mut users, entries)?;
    // Keep the running session's home in step with the account table.
    let mut session = CURRENT_SESSION.lock();
    if let Some(session) = session.as_mut() {
        if let Some(user) = users.iter().find(|user| user.uid == session.uid) {
            session.home = user.home.clone();
        }
    }
    Ok(())
}

fn update_metadata(users: &mut [User], entries: &[crate::fs::system_config::Account]) -> Result<(), &'static str> {
    validate_metadata(users, entries)?;
    for entry in entries {
        let user = users.iter_mut().find(|user| user.name == entry.name).ok_or("unknown account")?;
        user.description = entry.description.clone();
        user.home = entry.home.clone();
        user.shell = entry.shell.clone();
    }
    Ok(())
}

fn validate_metadata(users: &[User], entries: &[crate::fs::system_config::Account]) -> Result<(), &'static str> {
    if users.len() != entries.len() { return Err("account set differs from running system"); }
    for (index, entry) in entries.iter().enumerate() {
        if entries[..index].iter().any(|previous| previous.name == entry.name || previous.uid == entry.uid) {
            return Err("duplicate account identity");
        }
        if !users.iter().any(|user| user.name == entry.name && user.uid == entry.uid && user.gid == entry.gid) {
            return Err("account identity cannot be changed by metadata reload");
        }
    }
    Ok(())
}

/// Добавить нового пользователя
pub fn add_user(uid: u32, gid: u32, name: &str, home: &str) -> Result<(), &'static str> {
    let mut users = USERS.lock();
    // Проверяем уникальность uid
    if users.iter().any(|u| u.uid == uid) {
        return Err("uid already exists");
    }
    if users.iter().any(|u| u.name == name) {
        return Err("username already exists");
    }
    users.push(User::new(uid, gid, name, home, "/bin/sh"));
    Ok(())
}

/// Удалить пользователя
pub fn remove_user(name: &str) -> Result<(), &'static str> {
    let mut users = USERS.lock();
    if let Some(pos) = users.iter().position(|u| u.name == name) {
        if users[pos].uid == 0 {
            return Err("cannot remove root");
        }
        users.remove(pos);
        Ok(())
    } else {
        Err("user not found")
    }
}

#[cfg(test)]
mod config_tests {
    use super::*;
    use crate::fs::system_config::{parse_accounts, DEFAULT_PASSWD};

    fn table() -> Vec<User> {
        let mut result = alloc::vec![
            User::new(0, 0, "root", "/home/root", "/bin/sh"),
            User::new(1000, 1000, "user", "/home/user", "/bin/sh"),
        ];
        result[0].password_hash = 123;
        result[1].password_hash = 456;
        result
    }

    fn snapshot(users: &[User]) -> Vec<(u32, u32, String, String, String, String, u64)> {
        users.iter().map(|user| (user.uid, user.gid, user.name.clone(), user.description.clone(), user.home.clone(), user.shell.clone(), user.password_hash)).collect()
    }

    #[test]
    fn account_reload_changes_metadata_and_preserves_credentials_and_identity() {
        let mut users = table();
        let mut entries = parse_accounts(DEFAULT_PASSWD.as_bytes()).unwrap();
        entries[0].home = "/root".into();
        entries[1].description = "Test account".into();
        entries[1].shell = "/bin/test-shell".into();
        update_metadata(&mut users, &entries).unwrap();
        assert_eq!(users[0].home, "/root");
        assert_eq!(users[1].description, "Test account");
        assert_eq!(users[1].shell, "/bin/test-shell");
        assert_eq!((users[0].uid, users[0].gid, users[0].password_hash), (0, 0, 123));
        assert_eq!((users[1].uid, users[1].gid, users[1].password_hash), (1000, 1000, 456));
    }

    #[test]
    fn identity_changes_and_incomplete_files_have_no_partial_effects() {
        let mut users = table();
        let before = snapshot(&users);
        let entries = parse_accounts(DEFAULT_PASSWD.as_bytes()).unwrap();
        for mutation in 0..5 {
            let mut bad = entries.clone();
            bad[0].home = "/changed".into();
            match mutation {
                0 => bad[1].uid = 0,
                1 => bad[1].gid = 0,
                2 => bad[1].name = "other".into(),
                3 => { bad.pop(); },
                _ => bad[1] = bad[0].clone(),
            }
            assert!(update_metadata(&mut users, &bad).is_err());
            assert_eq!(snapshot(&users), before);
        }
    }
}

//! User-owned address book. Assignment copies the five connection fields to
//! a VM draft. Editing the book never writes a VM or WSL profile.
use super::settings::{dpapi, erase};
use rusqlite::{Connection, OptionalExtension, params};
use serde::{Deserialize, Serialize};
use std::{collections::HashSet, net::Ipv4Addr, path::Path};

const DB_ERROR: &str = "无法读取或保存住宅代理库，请检查当前 Windows 账户和数据库。";
const STALE: &str = "代理库已被其他窗口修改，请重新打开代理页。";
const LIMIT: usize = 512;
#[cfg(test)]
mod tests;

#[derive(Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Line {
    pub protocol: String,
    pub ip: String,
    pub port: u16,
    pub username: String,
    pub password: String,
}

impl Line {
    pub fn validate(&self) -> Result<(), &'static str> {
        if !matches!(self.protocol.as_str(), "socks5" | "http") || self.port == 0 {
            return Err("请选择 SOCKS5 或 HTTP，端口应为 1–65535。");
        }
        let host = &self.ip;
        let valid = match host.parse::<Ipv4Addr>() {
            Ok(ip) => {
                !ip.is_multicast() && !ip.is_link_local() && (1..240).contains(&ip.octets()[0])
            }
            Err(_) => {
                host.len() <= 253
                    && host.contains('.')
                    && host.split('.').all(|s| {
                        (1..=63).contains(&s.len())
                            && s.bytes()
                                .all(|b| b.is_ascii_alphanumeric() || b"-_".contains(&b))
                    })
                    && host
                        .rsplit('.')
                        .next()
                        .is_some_and(|s| !s.bytes().all(|b| b.is_ascii_digit()))
            }
        };
        if !valid {
            return Err("请填写有效的 IPv4 地址或域名。");
        }
        if [&self.username, &self.password]
            .iter()
            .any(|s| !(1..=255).contains(&s.len()) || s.chars().any(char::is_control))
            || self.protocol == "http" && self.username.contains(':')
        {
            return Err("用户名和密码均需 1–255 字节，HTTP 用户名不能含冒号。");
        }
        Ok(())
    }

    pub fn label(&self) -> String {
        format!(
            "{} · {}:{}",
            self.protocol.to_uppercase(),
            self.ip,
            self.port
        )
    }
}

pub fn parse_lines(text: &str) -> Result<Vec<Line>, String> {
    if text.len() > 128 * 1024 {
        return Err("代理列表超过 128 KiB。".into());
    }
    let mut list = Vec::new();
    for (i, raw) in text.trim_start_matches('\u{feff}').lines().enumerate() {
        if raw.trim().is_empty() {
            continue;
        }
        let (scheme, s) = raw
            .split_once("://")
            .filter(|(p, _)| !p.contains(':'))
            .unwrap_or(("socks5", raw));
        let mut cols = s.splitn(4, ':');
        let line = Line {
            protocol: scheme.to_ascii_lowercase(),
            ip: cols.next().unwrap_or_default().trim().to_owned(),
            port: cols.next().and_then(|s| s.trim().parse().ok()).unwrap_or(0),
            username: cols.next().unwrap_or_default().to_owned(),
            password: cols.next().unwrap_or_default().to_owned(),
        };
        line.validate()
            .map_err(|e| format!("第 {} 行格式错误。{e}", i + 1))?;
        list.push(line);
    }
    if list.is_empty() {
        return Err("请至少填写一条代理。".into());
    }
    Ok(list)
}

#[derive(Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct Item {
    pub name: String,
    pub line: Line,
}

impl Item {
    pub fn new(name: &str, line: Line) -> Result<Self, &'static str> {
        line.validate()?;
        let name = name.trim();
        if name.chars().count() > 64 || name.chars().any(char::is_control) {
            return Err("名称限 64 个字符，不能含控制符。");
        }
        let name = if name.is_empty() {
            format!("{}:{}", line.ip, line.port)
        } else {
            name.to_owned()
        };
        Ok(Self { name, line })
    }
}

#[derive(Clone, Default)]
pub struct Book {
    revision: u64,
    pub rows: Vec<Item>,
}

impl Book {
    pub fn open() -> Result<Self, &'static str> {
        let root = super::directory().map_err(|_| DB_ERROR)?;
        std::fs::create_dir_all(&root).map_err(|_| DB_ERROR)?;
        let db = root.join("residences.sqlite");
        let mut book = Self::load(&db)?;
        if book.revision == 0 {
            // Seed only once. A deliberate deletion must survive reopening.
            let (found, _) = machine_lines()?;
            book.merge(found)?;
            book.write(&db)?;
        }
        Ok(book)
    }
    fn load(path: &Path) -> Result<Self, &'static str> {
        let db = Connection::open(path).map_err(|_| DB_ERROR)?;
        db.execute_batch("CREATE TABLE IF NOT EXISTS book(
            id INTEGER PRIMARY KEY CHECK(id=1), revision INTEGER NOT NULL CHECK(revision>0), encrypted BLOB NOT NULL
        ) STRICT").map_err(|_|DB_ERROR)?;
        let row: Option<(u64, Vec<u8>)> = db
            .query_row("SELECT revision,encrypted FROM book WHERE id=1", [], |r| {
                Ok((r.get(0)?, r.get(1)?))
            })
            .optional()
            .map_err(|_| DB_ERROR)?;
        let Some((revision, data)) = row else {
            return Ok(Self::default());
        };
        let mut bytes = dpapi(&data, &binding(revision), false).map_err(|_| DB_ERROR)?;
        let parsed = serde_json::from_slice(&bytes);
        erase(&mut bytes);
        Ok(Self {
            revision,
            rows: parsed.map_err(|_| DB_ERROR)?,
        })
    }

    pub fn save(&mut self) -> Result<(), &'static str> {
        self.write(
            &super::directory()
                .map_err(|_| DB_ERROR)?
                .join("residences.sqlite"),
        )
    }

    fn write(&mut self, path: &Path) -> Result<(), &'static str> {
        let next = self.revision.checked_add(1).ok_or(DB_ERROR)?;
        let mut bytes = serde_json::to_vec(&self.rows).map_err(|_| DB_ERROR)?;
        let encrypted = dpapi(&bytes, &binding(next), true);
        erase(&mut bytes);
        let encrypted = encrypted.map_err(|_| DB_ERROR)?;
        let db = Connection::open(path).map_err(|_| DB_ERROR)?;
        let changed = if self.revision == 0 {
            db.execute(
                "INSERT OR IGNORE INTO book VALUES(1,?1,?2)",
                params![next, encrypted],
            )
        } else {
            db.execute(
                "UPDATE book SET revision=?1, encrypted=?2 WHERE id=1 AND revision=?3",
                params![next, encrypted, self.revision],
            )
        }
        .map_err(|_| DB_ERROR)?;
        if changed != 1 {
            return Err(STALE);
        }
        self.revision = next;
        Ok(())
    }

    pub fn set(&mut self, index: Option<usize>, item: Item) -> Result<usize, &'static str> {
        if self
            .rows
            .iter()
            .enumerate()
            .any(|(i, r)| Some(i) != index && r.line == item.line)
        {
            return Err("该代理已在列表中，连接信息完全相同。");
        }
        if let Some(i) = index {
            *self.rows.get_mut(i).ok_or(STALE)? = item;
            Ok(i)
        } else {
            self.merge(vec![item])?;
            Ok(self.rows.len() - 1)
        }
    }
    pub fn merge(&mut self, items: Vec<Item>) -> Result<usize, &'static str> {
        let mut seen: HashSet<_> = self.rows.iter().map(|v| v.line.clone()).collect();
        let fresh: Vec<_> = items
            .into_iter()
            .filter(|v| seen.insert(v.line.clone()))
            .collect();
        if self.rows.len() + fresh.len() > LIMIT {
            return Err("代理库最多保存 512 条，请减少导入数量。");
        }
        let n = fresh.len();
        self.rows.extend(fresh);
        Ok(n)
    }
}

fn binding(rev: u64) -> String {
    format!("WSLProxyLab-HyperV/residences/v1/{rev}")
}

pub fn machine_lines() -> Result<(Vec<Item>, usize), &'static str> {
    let mut found = Vec::new();
    let mut skipped = 0;
    for entry in super::catalog::catalog().map_err(|_| "无法读取 Hyper-V 环境列表。")? {
        let profile = match entry.target.profile() {
            Ok(Some(p)) => p,
            Ok(None) => continue,
            Err(_) => {
                skipped += 1;
                continue;
            }
        };
        if profile.residential["port"] == 0 {
            continue;
        }
        match serde_json::from_value(profile.residential)
            .ok()
            .and_then(|line| Item::new(&entry.spec.name, line).ok())
        {
            Some(item) => found.push(item),
            None => skipped += 1,
        }
    }
    Ok((found, skipped))
}

use super::*;

fn sample(password: &str) -> Item {
    let line = parse_lines(&format!("test.invalid:1080:demo:{password}"))
        .unwrap()
        .remove(0);
    Item::new("示例", line).unwrap()
}

#[test]
fn importer_preserves_secrets_and_rejects_a_bad_batch_without_echoing_it() {
    let lines =
        parse_lines("\u{feff}a.invalid:1080: demo :  a:b://c  \r\nHTTP://b.invalid:80:user:pw")
            .unwrap();
    assert_eq!(lines[0].username, " demo ");
    assert_eq!(lines[0].password, "  a:b://c  ");
    assert_eq!(lines[1].protocol, "http");
    for bad in [
        "",
        "ftp://a.invalid:80:u:pw",
        "a.invalid:0:u:pw",
        "255.255.255.255:80:u:pw",
        "invalid:900:u:pw",
        "a.invalid:80:u:\tpw",
        "1.2.3.456:80:u:pw",
    ] {
        assert!(parse_lines(bad).is_err());
    }
    let why = parse_lines("a.invalid:80:u:pw\nb.invalid:x:u:secret-fixture")
        .err()
        .unwrap();
    assert!(why.contains("第 2 行") && !why.contains("secret-fixture"));
    assert!(parse_lines(&" ".repeat(128 * 1024 + 1)).is_err());
}

#[test]
fn dedup_preserves_distinct_credentials_and_edits_do_not_rebind_copies() {
    let mut b = Book::default();
    assert_eq!(b.merge(vec![sample("a"), sample("a"), sample("b")]), Ok(2));
    let vm = b.rows[0].line.clone();
    assert!(b.set(Some(0), sample("b")).is_err());
    assert_eq!(b.set(Some(0), sample("c")), Ok(0));
    b.rows.remove(0);
    assert_eq!(vm.password, "a");
    assert_eq!(b.rows[0].line.password, "b");
    assert!(b.set(Some(99), sample("c")).is_err());
}

#[test]
fn address_book_persists_encrypted_and_rejects_stale_writers() {
    let root = std::env::temp_dir().join(format!("residences-{}", uuid::Uuid::new_v4()));
    std::fs::create_dir(&root).unwrap();
    let path = root.join("book.db");
    let mut a = Book::load(&path).unwrap();
    let mut stale = a.clone();
    a.set(None, sample("unique-test-secret")).unwrap();
    a.write(&path).unwrap();
    assert_eq!(stale.write(&path), Err(STALE));
    let bytes = std::fs::read(&path).unwrap();
    for s in ["unique-test-secret", "test.invalid"] {
        assert!(!bytes.windows(s.len()).any(|w| w == s.as_bytes()));
    }
    let mut b = Book::load(&path).unwrap();
    assert!(b.rows == a.rows);
    b.rows.clear();
    b.write(&path).unwrap();
    assert_eq!(a.write(&path), Err(STALE));
    let reopened = Book::load(&path).unwrap();
    assert!(reopened.rows.is_empty() && reopened.revision > 0);
    Connection::open(&path)
        .unwrap()
        .execute("UPDATE book SET revision=revision+1", [])
        .unwrap();
    assert!(Book::load(&path).is_err());
    std::fs::remove_file(path).unwrap();
    std::fs::remove_dir(root).unwrap();
}

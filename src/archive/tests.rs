use super::*;

#[test]
fn archive_columns_use_member_metadata_and_leave_missing_properties_unknown() {
    let index = Index::parse(b"Path = dir/a.Txt\nCreated = 2024-01-01 12:00:00\nAccessed = 2025-02-03 13:14:15\nAttributes = RHA_ -rw-r--r--\n\nPath = b\nAttributes = -rwx------\n").unwrap();
    let file = Path::new(r"C:\archive.7z");
    let member = index.members[0].entry(file);
    assert_eq!(member.extension(), "Txt");
    assert_eq!(member.details.attributes, Some(35));
    assert_eq!(
        member.details.created,
        archive_time("2024-01-01 12:00:00").and_then(model::details::to_filetime)
    );
    assert_eq!(
        member.details.accessed,
        archive_time("2025-02-03 13:14:15").and_then(model::details::to_filetime)
    );
    for missing in &index.members[1..] {
        assert_eq!(missing.entry(file).details, model::FileDetails::default());
    }
}

#[test]
fn names_cannot_escape_or_alias_windows_devices() {
    for name in [
        "../x",
        r"..\x",
        r"C:\outside",
        r"\\server\share",
        "ok/NUL.txt",
        "notes.txt:stream",
        "x/LPT²",
        "hello./a",
        "a//b",
        "wild*.txt",
    ] {
        assert!(safe_relative(name).is_none(), "{name}");
    }
    assert_eq!(
        safe_relative("资料/图 1.txt").unwrap(),
        Path::new("资料").join("图 1.txt")
    );
}

#[test]
#[ignore = "requires installed 7-Zip"]
fn rar_and_tar_read_members_without_modifying_the_container() {
    let dir = Scratch::new(&std::env::temp_dir()).unwrap();
    let rar = dir.0.join("notes.rar");
    let tar = dir.0.join("notes.tar");
    // Stored RAR4 fixture with one file, notes.txt, containing "archive sample".
    let fixture=b"Rar!\x1a\x07\x00\xcf\x90\x73\x00\x00\x0d\x00\x00\x00\x00\x00\x00\x00\
        \x9e\x11\x74\x00\x80\x29\x00\x0e\x00\x00\x00\x0e\x00\x00\x00\x02\x14\xc2\x2e\x16\
        \x00\x00\x21\x50\x14\x30\x09\x00\x20\x00\x00\x00notes.txtarchive sample\x04\xb0\x7b\x00\x00\x07\x00";
    fs::write(&rar, fixture).unwrap();
    let note = dir.0.join("notes.txt");
    fs::write(&note, b"archive sample").unwrap();
    run(seven("a")
        .unwrap()
        .current_dir(&dir.0)
        .arg("-ttar")
        .arg("--")
        .arg(&tar)
        .arg("notes.txt"))
    .unwrap();
    for file in [&rar, &tar] {
        let before = fs::read(file).unwrap();
        let rows = listing(file, file, false).unwrap();
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0].name, "notes.txt");
        let paths = extract(file, std::slice::from_ref(&rows[0].path)).unwrap();
        assert_eq!(fs::read(&paths[0]).unwrap(), b"archive sample");
        assert!(add(file, file, std::slice::from_ref(&note)).is_err());
        assert_eq!(fs::read(file).unwrap(), before);
        let staging = paths[0].parent().unwrap();
        assert_eq!(staging.parent(), Some(cache_dir().unwrap().as_path()));
        fs::remove_dir_all(staging).unwrap();
    }
}

#[test]
#[ignore = "requires installed 7-Zip"]
fn zip_and_7z_browse_search_extract_and_add_inside_a_subfolder() {
    let sandbox = Scratch::new(&std::env::temp_dir()).unwrap();
    let src = sandbox.0.join("seed");
    fs::create_dir_all(src.join("资料/empty")).unwrap();
    fs::write(src.join("资料/original.txt"), b"original contents").unwrap();
    let original_time = SystemTime::UNIX_EPOCH + Duration::from_secs(1_707_000_000);
    OpenOptions::new()
        .write(true)
        .open(src.join("资料/original.txt"))
        .unwrap()
        .set_modified(original_time)
        .unwrap();
    fs::write(src.join("root.txt"), b"root").unwrap();
    let other = sandbox.0.join("input");
    fs::create_dir_all(other.join("新目录")).unwrap();
    fs::write(other.join("新目录/file.bin"), [0, 1, 255, 0, 17]).unwrap();
    fs::write(other.join("@list.txt"), b"literal name").unwrap();
    for format in ["zip", "7z"] {
        let file = sandbox.0.join(format!("中文 测试.{format}"));
        run(seven("a")
            .unwrap()
            .current_dir(&src)
            .arg(format!("-t{format}"))
            .arg("--")
            .arg(&file)
            .args(["资料", "root.txt"]))
        .unwrap();
        let dir = file.join("资料");
        let top = listing(&file, &file, false).unwrap();
        assert_eq!(top.len(), 2);
        assert!(top.iter().any(|r| r.directory && r.path == dir));
        assert_eq!(search(&file, &file, "*.txt", true, false).unwrap().len(), 2);
        assert_eq!(
            search(&file, &file, "*.txt", false, false).unwrap().len(),
            1
        );
        add(
            &file,
            &dir,
            &[other.join("新目录"), other.join("@list.txt")],
        )
        .unwrap();
        let members = listing(&file, &dir, false).unwrap();
        assert_eq!(members.len(), 4, "{format}: {members:?}");
        assert!(members
            .iter()
            .any(|r| r.name == "@list.txt" && r.size == Some(12)));
        assert_eq!(listing(&file, &file, false).unwrap().len(), 2);
        let before = fs::read(&file).unwrap();
        assert!(add(&file, &dir, &[other.join("@list.txt")]).is_err());
        assert_eq!(fs::read(&file).unwrap(), before);
        let outputs = extract(&file, std::slice::from_ref(&dir)).unwrap();
        let tree = &outputs[0];
        assert_eq!(
            fs::metadata(tree.join("original.txt"))
                .unwrap()
                .modified()
                .unwrap(),
            original_time
        );
        assert_eq!(
            fs::read(tree.join("original.txt")).unwrap(),
            b"original contents"
        );
        assert_eq!(
            fs::read(tree.join("新目录/file.bin")).unwrap(),
            [0, 1, 255, 0, 17]
        );
        assert_eq!(fs::read(tree.join("@list.txt")).unwrap(), b"literal name");
        assert!(tree.join("empty").is_dir());
        let one = extract(&file, &[dir.join("@list.txt")]).unwrap();
        assert_eq!(fs::read(&one[0]).unwrap(), b"literal name");
        for output in [&one[0], tree] {
            let staging = output.parent().unwrap();
            assert_eq!(staging.parent(), Some(cache_dir().unwrap().as_path()));
            fs::remove_dir_all(staging).unwrap();
        }
    }
}

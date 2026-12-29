#![cfg(target_os = "linux")]

use std::{fs, process::Command};

#[test]
fn cached_machine_code_tracks_edits_relocations_and_abi() {
    let dir = std::env::temp_dir().join(format!("lpp-incremental-{}", std::process::id()));
    let _ = fs::remove_dir_all(&dir);
    fs::create_dir_all(&dir).unwrap();
    let functions: String = (0..80)
        .map(|n| format!("def f{n}(x: Int) -> Int:\n    return x + {n}\n\n"))
        .collect();
    fs::write(dir.join("helpers.lpp"), &functions).unwrap();
    let main = "import helpers\n\ndef main():\n    print(f5(10))\n";
    fs::write(dir.join("main.lpp"), main).unwrap();
    let build = |cached: bool, expected: &str| {
        let mut cmd = Command::new(env!("CARGO_BIN_EXE_lpp"));
        cmd.current_dir(&dir)
            .env("XDG_CACHE_HOME", &dir)
            .env("LPP_PROFILE", "1")
            .env_remove("LPP_NO_CACHE")
            .args(["main.lpp", "-O0", "-o", "app"]);
        if !cached {
            cmd.env("LPP_NO_CACHE", "1")
                .env("LPP_CODEGEN_BATCH", "1")
                .env("LPP_CODEGEN_THREADS", "1");
        }
        let result = cmd.output().unwrap();
        let log = String::from_utf8_lossy(&result.stderr);
        assert!(result.status.success(), "{log}");
        let run = Command::new(dir.join("app")).output().unwrap();
        assert!(run.status.success());
        assert_eq!(String::from_utf8_lossy(&run.stdout), expected);
        (fs::read(dir.join("app")).unwrap(), log.into_owned())
    };
    let (cold, log) = build(true, "15\n");
    assert!(log.contains("cache hits: 0/81"), "{log}");
    let (warm, log) = build(true, "15\n");
    assert!(log.contains("cache hits: 81/81"), "{log}");
    assert!(warm == cold);

    let edited = functions.replace("x + 5\n", "x + 555\n");
    fs::write(dir.join("helpers.lpp"), edited).unwrap();
    let (changed, log) = build(true, "565\n");
    assert!(log.contains("cache hits: 80/81"), "{log}");
    assert!(changed != cold && changed == build(false, "565\n").0);

    // Same call signature, different target. Rebinding must use this module.
    fs::write(dir.join("main.lpp"), main.replace("f5(", "f7(")).unwrap();
    assert!(build(true, "17\n").0 == build(false, "17\n").0);

    let abi = functions
        .replace("f5(x: Int)", "f5(x: Int, y: Int)")
        .replace("x + 5\n", "x + y\n");
    fs::write(dir.join("helpers.lpp"), abi).unwrap();
    fs::write(dir.join("main.lpp"), main.replace("f5(10)", "f5(10, 31)")).unwrap();
    assert!(build(true, "41\n").0 == build(false, "41\n").0);

    let cache = dir.join("lpp/clif-v1");
    for file in fs::read_dir(cache).unwrap() {
        fs::write(file.unwrap().path(), b"truncated").unwrap();
    }
    let (rebuilt, log) = build(true, "41\n");
    assert!(log.contains("cache hits: 0/81"), "{log}");
    assert!(rebuilt == build(false, "41\n").0);
    fs::remove_dir_all(dir).unwrap();
}

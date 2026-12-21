use serde_json::Value;
use sqlx::{ConnectOptions, PgPool};
use std::{fs, process::Command};
use tarbox::storage::*;
use tempfile::TempDir;
const CONFIG: &str = r#"
[[mounts]]
name="a"
path="/a"
source="working_layer"
mode="rw"
[[mounts]]
name="b"
path="/b"
source="working_layer"
mode="rw"
file=true
"#;
struct Cli {
    dir: TempDir,
    db: String,
}
impl Cli {
    async fn new(pool: &PgPool) -> Self {
        for n in ["owner", "guest"] {
            TenantOperations::new(pool)
                .create(CreateTenantInput { tenant_name: n.into() })
                .await
                .unwrap();
        }
        let c = Self {
            dir: tempfile::tempdir().unwrap(),
            db: pool.connect_options().to_url_lossy().to_string(),
        };
        c.config(CONFIG);
        c.ok("mount apply --config m.toml");
        c
    }
    fn config(&self, s: &str) {
        fs::write(self.dir.path().join("m.toml"), s).unwrap()
    }
    fn run(&self, args: &str, ok: bool) -> String {
        let mut cmd = Command::new(env!("CARGO_BIN_EXE_tarbox"));
        cmd.current_dir(self.dir.path())
            .env("DATABASE_URL", &self.db)
            .env("TARBOX_HOST_ALLOWED_PATHS", self.dir.path())
            .env("TARBOX_HOST_DENIED_PATHS", self.dir.path().join("blocked"))
            .args(args.split_whitespace());
        if !args.contains("--tenant") {
            cmd.args(["--tenant", "owner"]);
        }
        let r = cmd.output().unwrap();
        assert_eq!(r.status.success(), ok, "{args}: {}", String::from_utf8_lossy(&r.stderr));
        String::from_utf8(r.stdout).unwrap()
    }
    fn ok(&self, s: &str) -> String {
        self.run(s, true)
    }
    fn fail(&self, s: &str) {
        self.run(s, false);
    }
    fn json(&self, s: &str) -> Value {
        serde_json::from_str(&self.ok(s)).unwrap()
    }
    fn live(&self) {
        self.ok("publish --mount a --name demo");
    }
}
macro_rules! cli {
    ($test:ident,|$c:ident|$body:block) => {
        #[sqlx::test]
        async fn $test(pool: PgPool) {
            let $c = Cli::new(&pool).await;
            $body
        }
    };
}
cli!(apply, |c| {
    c.ok("touch /a/f");
    c.ok("write /a/f hello");
    c.ok("mount apply -c m.toml");
    assert!(c.ok("cat /a/f").contains("hello"));
});
cli!(invalid, |c| {
    c.config("bad");
    c.fail("mount apply -c m.toml");
    assert_eq!(c.json("mount list --json").as_array().unwrap().len(), 2);
});
cli!(table, |c| {
    assert!(c.ok("mount list").contains("a\t/a\tworking_layer\trw"));
});
cli!(toml, |c| {
    let s = c.ok("mount list --toml");
    c.config(&s);
    c.ok("mount validate -c m.toml");
});
cli!(export, |c| {
    c.ok("mount export -o out.toml");
    c.ok("mount apply -c out.toml");
});
cli!(clear, |c| {
    c.ok("mount clear");
    assert_eq!(c.ok("mount list --json").trim(), "[]");
});
cli!(remove, |c| {
    c.ok("mount remove -m a");
    c.fail("stat /a");
    c.ok("stat /b");
});
cli!(toggle, |c| {
    c.ok("mount disable -m a");
    c.fail("stat /a");
    c.ok("mount enable -m a");
    c.ok("stat /a");
});
cli!(update, |c| {
    c.ok("mount update -m a --mode ro");
    c.fail("touch /a/f");
    c.ok("mount update -m a --mode rw");
    c.ok("touch /a/f");
});
cli!(resolve, |c| {
    assert_eq!(c.json("mount resolve /a/file")["resolved"]["relative_path"], "file");
});
cli!(single_file, |c| {
    c.ok("write /b abc");
    assert!(c.ok("cat /b").contains("abc"));
    c.fail("touch /b/child");
});
cli!(nested, |c| {
    c.config(&CONFIG.replace("/b", "/a/b"));
    c.fail("mount validate -c m.toml");
});
cli!(single_snapshot, |c| {
    c.ok("snapshot -m a --name s");
    assert_eq!(c.json("mount layers -m a").as_array().unwrap().len(), 3);
});
cli!(multi, |c| {
    assert_eq!(c.json("snapshot -m a -m b --name s").as_array().unwrap().len(), 2);
});
cli!(all, |c| {
    assert_eq!(c.json("snapshot --all --name s").as_array().unwrap().len(), 2);
});
cli!(skip, |c| {
    assert_eq!(c.json("snapshot --all --skip-unchanged --name s")[0]["skipped"], true);
});
cli!(missing, |c| {
    c.fail("snapshot -m missing --name s");
});
cli!(restore, |c| {
    c.ok("write /b abc");
    c.ok("snapshot -m b --name s");
    c.ok("write /b def");
    c.ok("mount restore -m b --layer s");
    assert!(c.ok("cat /b").contains("abc"));
});
cli!(live, |c| {
    c.live();
    assert_eq!(c.json("layer publish-info demo")["target_type"], "working_layer");
});
cli!(fixed, |c| {
    c.ok("snapshot -m a --name s");
    assert_eq!(c.json("publish -m a --name demo --layer s")["target_type"], "layer");
});
cli!(publications, |c| {
    c.live();
    assert_eq!(c.json("publish list --json")[0]["publish_name"], "demo");
    assert!(c.ok("publish list").contains("demo"));
});
cli!(unpublish, |c| {
    c.live();
    c.ok("unpublish -m a");
    c.fail("layer publish-info demo");
});
cli!(browse, |c| {
    c.live();
    assert_eq!(
        c.json("layer list-published --tenant guest --scope public --owner owner --json")[0]["publish_name"],
        "demo"
    );
});
cli!(allow, |c| {
    c.ok("publish -m a --name demo --scope allow_list");
    c.fail("layer publish-info demo --tenant guest");
    c.ok("layer publish-allow demo guest");
    c.ok("layer publish-info demo --tenant guest");
    c.ok("layer publish-revoke demo guest");
    c.fail("layer publish-info demo --tenant guest");
});
cli!(change, |c| {
    c.live();
    c.fail("layer publish-update demo --tenant guest --description test");
    assert_eq!(
        c.json("layer publish-update demo --description reviewed")["description"],
        "reviewed"
    );
});
cli!(host, |c| {
    let root = c.dir.path();
    fs::write(root.join("seed"), b"original").unwrap();
    fs::write(root.join("blocked"), b"secret").unwrap();
    std::os::unix::fs::symlink("/etc/passwd", root.join("outside")).unwrap();
    c.config(&format!(
        r#"[[mounts]]
path="/host"
source="host:{}"
mode="rw"
[[mounts]]
path="/copy"
source="host:{}"
mode="cow"
"#,
        root.display(),
        root.display()
    ));
    c.ok("mount apply -c m.toml");
    c.fail("cat /host/outside");
    c.fail("cat /host/blocked");
    c.fail("cat /host/../seed");
    c.ok("write /copy/seed shadow");
    assert_eq!(fs::read(root.join("seed")).unwrap(), b"original");
    c.ok("write /host/seed edited");
    assert_eq!(fs::read(root.join("seed")).unwrap(), b"edited");
    assert!(c.ok("cat /copy/seed").contains("shadow"));
    c.ok("mkdir /host/d");
    c.ok("touch /host/d/f");
    assert!(c.ok("ls /host/d").contains("f"));
    c.ok("rm /host/d/f");
    c.ok("rmdir /host/d");
});

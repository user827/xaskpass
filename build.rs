use std::path::{Path, PathBuf};

fn get_git_version() -> Result<String, Box<dyn std::error::Error>> {
    // Without a repository of its own git would describe one further up, which the package is
    // only a part of.
    if !Path::new(".git").exists() {
        return Err("not a git repository".into());
    }
    let dirs = std::process::Command::new("git")
        .args(["rev-parse", "--git-dir", "--git-common-dir"])
        .output()?;
    let dirs = String::from_utf8(dirs.stdout)?;
    let mut dirs = dirs.lines().map(Path::new);
    // `.git` is not always the repository. A linked worktree has a HEAD of its own somewhere else
    // and shares the refs with the other worktrees.
    let git_dir = dirs.next().ok_or("no git dir")?;
    let common_dir = dirs.next().ok_or("no common git dir")?;

    let head = git_dir.join("HEAD");
    println!("cargo:rerun-if-changed={}", head.display());
    let head = std::fs::read_to_string(head)?;
    // A detached HEAD holds a bare commit hash instead of `ref: <branch>`.
    if let Some(branch) = head.strip_prefix("ref:") {
        let branch = common_dir.join(branch.trim());
        // A packed ref has no file of its own, and cargo considers a missing path as always
        // changed. The next commit creates the file again somewhere below refs/heads.
        if branch.exists() {
            println!("cargo:rerun-if-changed={}", branch.display());
        } else {
            println!(
                "cargo:rerun-if-changed={}",
                common_dir.join("refs/heads").display()
            );
        }
    }
    // The version also changes when the commit gets tagged. With the reftable format all the refs
    // are in one directory and the paths above never change.
    for name in ["packed-refs", "refs/tags", "reftable"] {
        let path = common_dir.join(name);
        if path.exists() {
            println!("cargo:rerun-if-changed={}", path.display());
        }
    }
    let git_version = std::process::Command::new("git").arg("describe").output()?;
    let mut git_version = String::from_utf8(git_version.stdout)?;
    git_version.pop();
    let full_version = git_version.strip_prefix('v').ok_or("error")?.to_owned();
    Ok(full_version)
}
fn main() {
    println!("cargo:rerun-if-changed=build.rs");

    let full_version =
        get_git_version().unwrap_or_else(|_| std::env::var("CARGO_PKG_VERSION").unwrap());

    assert!(
        full_version.starts_with(&std::env::var("CARGO_PKG_VERSION").unwrap()),
        "latest git tag does not match the version set in cargo: {} vs {}",
        full_version,
        std::env::var("CARGO_PKG_VERSION").unwrap()
    );

    println!(
        "cargo:rustc-env=XASKPASS_BUILD_FULL_VERSION={}",
        full_version
    );

    println!("cargo:rerun-if-env-changed=XASKPASS_BUILDDIR");
    // A directory given for the output keeps the bindings: they are generated only when they are
    // missing. The ones in the directory of cargo are generated again whenever cargo sees that
    // a header has changed.
    let (out_path, keep_bindings) = match std::env::var_os("XASKPASS_BUILDDIR") {
        Some(path) => (std::fs::canonicalize(path).unwrap(), true),
        None => match std::fs::canonicalize("pregen") {
            Err(_) => (PathBuf::from(std::env::var_os("OUT_DIR").unwrap()), false),
            Ok(path) => (path, true),
        },
    };

    println!("cargo:rerun-if-changed=xaskpass.man.in");
    let mut man = std::fs::read_to_string("xaskpass.man.in").unwrap();
    man = man.replace("{VERSION}", &full_version);
    std::fs::write(out_path.join("xaskpass.man"), man).unwrap();

    // The features cargo builds with are told in the environment.
    let x11 = std::env::var_os("CARGO_FEATURE_X11").is_some();
    let xkbcommon_libs: &[(&str, &str)] = if x11 {
        &[("xkbcommon", "0.10"), ("xkbcommon-x11", "0.10")]
    } else {
        &[("xkbcommon", "0.10")]
    };

    // The bindings are not the same with the X11 part. A file of its own for them keeps a
    // build from using the ones which were kept from a build with other features.
    let xkbcommon_bindings = if x11 {
        "xkbcommon-x11.rs"
    } else {
        "xkbcommon.rs"
    };

    let deps = [
        (
            xkbcommon_libs,
            &[
                ("src/keyboard/ffi.h", xkbcommon_bindings, "xkb_.*|XKB_.*"),
                ("src/keyboard/ffi_names.h", "xkbcommon-names.rs", ".*"),
                ("src/keyboard/ffi_keysyms.h", "xkbcommon-keysyms.rs", ".*"),
            ] as &[(&str, &str, &str)],
        ),
        (
            &[("pango", "1.30")],
            &[(
                "src/dialog/pango_sys_fixes.h",
                "pango_sys_fixes.rs",
                "PangoLogAttr",
            )],
        ),
    ];

    println!(
        "cargo:rustc-env=XASKPASS_BUILD_HEADER_DIR={}",
        out_path.display()
    );

    for (libs, headers) in deps {
        let mut include_paths = vec![];
        for (dep, version) in libs {
            match pkg_config::Config::new()
                .atleast_version(version)
                .probe(dep)
            {
                Err(s) => {
                    eprintln!("{}", s);
                    std::process::exit(1);
                }
                Ok(lib) => include_paths.extend(lib.include_paths),
            }
        }

        for (header, out, whitelist) in headers {
            let out = out_path.join(out);
            if keep_bindings {
                // Removing the file is how it gets generated again.
                println!("cargo:rerun-if-changed={}", out.display());
                if out.exists() {
                    continue;
                }
            }
            // The output must not be watched when it is written on every run: it would always
            // be newer than the run cargo compares it with.
            println!("cargo:rerun-if-changed={}", header);

            let mut bindgen = bindgen::Builder::default()
                .header(*header)
                .parse_callbacks(Box::new(bindgen::CargoCallbacks::new()))
                .allowlist_function(whitelist)
                .allowlist_type(whitelist)
                .allowlist_var(whitelist)
                .default_enum_style(bindgen::EnumVariation::ModuleConsts);
            if x11 {
                // The header includes the X11 part of xkbcommon only with this.
                bindgen = bindgen.clang_arg("-DXASKPASS_X11");
            }
            for inc in &include_paths {
                bindgen = bindgen
                    .clang_arg("-I")
                    .clang_arg(inc.as_os_str().to_string_lossy());
            }
            let bindings = bindgen.generate().expect("Unable to generate bindings");
            bindings
                .write_to_file(out)
                .expect("Couldn't write bindings!");
        }
    }
}

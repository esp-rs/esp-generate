//! `esp-generate check` — render a template across its option sweep and report
//! what breaks, without writing anything.

use std::fmt::Write as _;
use std::path::{Path, PathBuf};
use std::process::Command;

use anyhow::{Result, bail};

use esp_generate::Loaded;
use esp_generate::config::flatten_options;
use esp_generate::contract;
use esp_generate::sweep::{self, SweepOptions};
use esp_generate::template::GeneratorOption;

use crate::render;

/// What went wrong, and for which selection.
struct Failure {
    options: Vec<String>,
    message: String,
}

/// How much of the template to exercise.
pub struct Request {
    pub sweep: SweepOptions,
    pub origin: render::TemplateOrigin,
    /// Also generate each combination to a temporary directory and run cargo
    /// over it.
    pub build: bool,
    /// List the combinations and stop.
    pub dry_run: bool,
}

pub fn run(loaded: &Loaded, request: &Request) -> Result<()> {
    if request.build && !loaded.manifest.is_cargo_project() {
        bail!(
            "`--build` runs cargo over each combination, and this template is not a Cargo project"
        );
    }

    let combinations = sweep::enumerate(&loaded.template, &loaded.resolved, &request.sweep)
        .map_err(|e| anyhow::anyhow!("{e}"))?;

    if request.dry_run {
        for combination in &combinations {
            println!("{}", combination.join(", "));
        }
        println!("{} combinations", combinations.len());
        return Ok(());
    }

    println!(
        "Checking {} combination{}{}",
        combinations.len(),
        if combinations.len() == 1 { "" } else { "s" },
        if request.build { ", with a build" } else { "" }
    );

    let flat_options = flatten_options(&loaded.template.options);
    let esp_hal_version = loaded
        .source
        .get("Cargo.toml")
        .filter(|_| loaded.manifest.is_cargo_project())
        .map(|raw| crate::cargo::CargoToml::load(raw.as_ref()))
        .transpose()
        .map_err(|e| anyhow::anyhow!("template `Cargo.toml` is unreadable: {e}"))?
        .map(|versions| render::esp_hal_version_full(&versions.dependency_version("esp-hal")));

    let mut failures = Vec::new();
    let mut predicates_used: Vec<&'static str> = Vec::new();
    for combination in &combinations {
        match check_one(
            loaded,
            combination,
            &flat_options,
            esp_hal_version.as_deref(),
            &request.origin,
            request.build,
        ) {
            Ok(used) => {
                for name in used {
                    if !predicates_used.contains(&name) {
                        predicates_used.push(name);
                    }
                }
            }
            Err(e) => failures.push(Failure {
                options: combination.clone(),
                message: format!("{e:#}"),
            }),
        }
    }

    report_required_version(loaded, &predicates_used, failures.is_empty());

    if failures.is_empty() {
        println!("No problems found.");
        return Ok(());
    }

    let mut report = String::new();
    for failure in &failures {
        let _ = write!(
            report,
            "\n  -o {}\n     {}\n",
            failure.options.join(" -o "),
            failure.message.replace('\n', "\n     ")
        );
    }
    bail!(
        "{} of {} combinations failed:\n{report}",
        failures.len(),
        combinations.len()
    );
}

/// Warn when a template declares an older `sdk_version` than the predicates it
/// uses require. Counts only SDK predicates, and only when every combination
/// rendered — a failed one evaluated an unknown share of the template.
fn report_required_version(loaded: &Loaded, predicates_used: &[&str], complete: bool) {
    if !complete {
        return;
    }

    let declared = &loaded.manifest.sdk_version;
    let required = contract::minimum_version(predicates_used.iter().copied());

    if &required > declared {
        println!(
            "This template declares `sdk_version = \"{declared}\"` but uses features from \
             {required}. Raise it, or older generators will fail on it."
        );
    }
}

/// Render one combination, returning the SDK predicates it evaluated.
fn check_one(
    loaded: &Loaded,
    selected: &[String],
    flat_options: &[GeneratorOption],
    esp_hal_version: Option<&str>,
    origin: &render::TemplateOrigin,
    build: bool,
) -> Result<Vec<&'static str>> {
    let dir = build
        .then(|| {
            tempfile::Builder::new()
                .prefix("esp-generate-check-")
                .tempdir()
        })
        .transpose()?;
    let project = match (&dir, origin) {
        (Some(dir), _) => dir.path().join("check"),
        (None, render::TemplateOrigin::Repository(_)) => std::env::current_dir()?.join("check"),
        (None, _) => PathBuf::from("check"),
    };

    let (facts, _target) = render::facts(
        loaded,
        selected,
        flat_options,
        &render::HostValues {
            project_name: "check".to_string(),
            generate_parameters: selected
                .iter()
                .map(|o| format!("-o {o}"))
                .collect::<Vec<_>>()
                .join(" "),
            esp_hal_version_full: esp_hal_version.map(str::to_string),
            rust_toolchain: None,
            origin: origin.clone(),
            project_dir: project.clone(),
        },
    )?;

    let planned = render::plan(loaded, selected, flat_options, &facts)?;

    if !build {
        return Ok(planned.predicates_used);
    }

    for (out_path, contents) in planned.files {
        let out_path = project.join(out_path);
        std::fs::create_dir_all(out_path.parent().unwrap())?;
        std::fs::write(out_path, contents)?;
    }
    let steps = loaded.manifest.steps();
    render::format_project(&steps, &project)?;

    cargo(&project, &["check", "--all-targets"])?;
    if selected.iter().any(|o| o == "embedded-test") {
        cargo(&project, &["test", "--no-run"])?;
    }
    cargo(&project, &["clippy", "--no-deps", "--", "-Dwarnings"])?;
    if steps.cargo_fmt {
        cargo(
            &project,
            &[&["fmt", "--", "--check"][..], &render::RUSTFMT_CONFIG].concat(),
        )?;
    }

    Ok(planned.predicates_used)
}

/// Run cargo in the generated project, surfacing its own diagnostics.
fn cargo(project: &Path, args: &[&str]) -> Result<()> {
    let output = Command::new("cargo")
        .args(args)
        // The generated project pins its own toolchain.
        .env_remove("RUSTUP_TOOLCHAIN")
        .current_dir(project)
        .output()?;

    if !output.status.success() {
        // `fmt --check` reports its diff on stdout, everything else on stderr.
        let mut report = String::from_utf8_lossy(&output.stderr).trim().to_string();
        let stdout = String::from_utf8_lossy(&output.stdout);
        if !stdout.trim().is_empty() {
            report.push('\n');
            report.push_str(stdout.trim());
        }
        bail!("`cargo {}` failed:\n{}", args.join(" "), report.trim());
    }
    Ok(())
}

#[cfg(test)]
mod test {
    use super::*;
    use esp_generate::TemplateSource;

    /// Write a template to a fresh directory and load it.
    fn template(files: &[(&str, &str)]) -> (tempfile::TempDir, Loaded) {
        let dir = tempfile::Builder::new()
            .prefix("esp-generate-check-test-")
            .tempdir()
            .unwrap();
        for (path, contents) in files {
            let full = dir.path().join(path);
            std::fs::create_dir_all(full.parent().unwrap()).unwrap();
            std::fs::write(full, contents).unwrap();
        }
        let loaded = Loaded::open(TemplateSource::Directory(dir.path().to_path_buf()))
            .expect("fixture template must load");
        (dir, loaded)
    }

    const MANIFEST: &str = "sdk_version = \"0.1.0\"\n";
    const OPTIONS: &str = r#"
options:
  - !Option
    name: alpha
    display_name: Alpha
  - !Option
    name: beta
    display_name: Beta
"#;

    fn request() -> Request {
        Request {
            sweep: SweepOptions::default(),
            origin: render::TemplateOrigin::Unknown,
            build: false,
            dry_run: false,
        }
    }

    #[test]
    fn a_template_that_renders_everywhere_passes() {
        let (_dir, loaded) = template(&[
            ("metadata.toml", MANIFEST),
            ("template.yaml", OPTIONS),
            ("Cargo.toml", "[package]\nname = \"x\"\n"),
            (
                "src/main.rs",
                "//%if option(\"alpha\")\n//+let a = 1;\n//%endif\n",
            ),
        ]);
        assert!(run(&loaded, &request()).is_ok());
    }

    /// The gap `check` exists to close: a name in a branch one generation
    /// never evaluates.
    #[test]
    fn a_typo_in_a_branch_no_single_generation_reaches_is_caught() {
        let (_dir, loaded) = template(&[
            ("metadata.toml", MANIFEST),
            ("template.yaml", OPTIONS),
            ("Cargo.toml", "[package]\nname = \"x\"\n"),
            (
                "src/main.rs",
                "//%if option(\"alpha\")\n//%if option(\"nonexistent\")\n//+let a = 1;\n//%endif\n//%endif\n",
            ),
        ]);

        let err = run(&loaded, &request()).unwrap_err().to_string();
        assert!(err.contains("nonexistent"), "{err}");
        assert!(err.contains("-o alpha"), "{err}");
    }

    const NON_RUST: &str = "sdk_version = \"0.1.0\"\n[project]\ntype = \"other\"\n";

    #[test]
    fn a_template_with_no_cargo_manifest_is_checkable() {
        let (_dir, loaded) = template(&[
            ("metadata.toml", NON_RUST),
            ("template.yaml", OPTIONS),
            (
                "CMakeLists.txt",
                "#%if option(\"alpha\")\n#+set(A 1)\n#%endif\n",
            ),
            ("main/main.c", "int main(void) { return 0; }\n"),
        ]);
        run(&loaded, &request()).expect("a non-Cargo template must check like any other");
    }

    #[test]
    fn building_a_template_that_is_not_a_cargo_project_is_refused() {
        let (_dir, loaded) = template(&[
            ("metadata.toml", NON_RUST),
            ("template.yaml", OPTIONS),
            ("main/main.c", "int main(void) { return 0; }\n"),
        ]);

        let err = run(
            &loaded,
            &Request {
                build: true,
                ..request()
            },
        )
        .unwrap_err()
        .to_string();
        assert!(err.contains("not a Cargo project"), "{err}");
    }

    #[test]
    fn an_output_path_escaping_the_project_is_caught() {
        let (_dir, loaded) = template(&[
            (
                "metadata.toml",
                format!(
                    "{MANIFEST}emit = [{{ path = \"src/main.rs\", as = \"../escaped.rs\" }}]\n"
                )
                .as_str(),
            ),
            ("template.yaml", OPTIONS),
            ("Cargo.toml", "[package]\nname = \"x\"\n"),
            ("src/main.rs", "fn main() {}\n"),
        ]);

        let err = run(&loaded, &request()).unwrap_err().to_string();
        assert!(err.contains("unsafe output path"), "{err}");
    }
}

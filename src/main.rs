use homeboy::cli_runtime::CliRuntime;

fn main() -> std::process::ExitCode {
    homeboy_core::daemon::record_running_executable();
    let args: Vec<String> = std::env::args().collect();
    #[cfg(target_os = "linux")]
    {
        if args.get(1).map(String::as_str) == Some("__execution_supervisor") {
            homeboy_core::engine::command::run_execution_supervisor_child(
                args.get(2..).unwrap_or_default(),
            );
        }
        // `/proc/self/exe` execs this exact image even after a self-upgrade
        // replaces or deletes the file, so supervisor and controller never skew.
        let _ = homeboy_core::engine::command::register_execution_supervisor_executable(
            "/proc/self/exe",
        );
    }
    // Stable, store-free installer query. Never initialize or migrate state here.
    if args.get(1).map(String::as_str) == Some("--observation-schema-version") {
        println!(
            "{}",
            homeboy_core::observation::store::CURRENT_SCHEMA_VERSION
        );
        return std::process::ExitCode::SUCCESS;
    }
    // Read migration metadata even when this binary cannot open that schema.
    if let [_, flag, path] = args.as_slice() {
        if flag == "--recorded-observation-schema-version" {
            return match homeboy_core::observation::store::status_at_path(std::path::Path::new(
                path,
            )) {
                Ok(status) => {
                    println!("{}", status.schema_version);
                    std::process::ExitCode::SUCCESS
                }
                Err(error) => {
                    eprintln!("{error}");
                    std::process::ExitCode::FAILURE
                }
            };
        }
    }
    if args.get(1).map(String::as_str) == Some("__homeboy_status_probe") {
        return homeboy::commands::project::run_status_probe_child(args.get(2));
    }
    if args.get(1).map(String::as_str) == Some(homeboy_core::extension::runtime_json::CHILD_COMMAND)
    {
        return homeboy::commands::runtime_json::run_runtime_json_child(
            args.get(2..).unwrap_or_default(),
        );
    }
    if let Some(exit_code) = homeboy::cli_runtime::run_update_help_fast_path(&args) {
        return exit_code;
    }
    homeboy_core::heap::spawn_heap_releaser();
    let runtime = CliRuntime::new();
    if let Some(exit_code) = runtime.run_startup_fast_path(&args) {
        return exit_code;
    }
    runtime.run_from_args(args)
}

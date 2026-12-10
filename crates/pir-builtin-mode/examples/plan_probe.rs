//! Real-machine probe for the plan of record (`<session>.plan.json`).
//!
//! Drives the *actual* `plan_file` read/write path against a temporary
//! directory, so a shell check can assert the contract a user's plan depends
//! on: the sidecar name, ordered tasks, progress, the version gate and the
//! legacy shape. The host calls exactly this code
//! (`crates/pir-core/src/plugins/builtin/mode/mod.rs::write_plan_file`).
//!
//! ```text
//! cargo run -p pir-builtin-mode --example plan_probe -- write /tmp/s.jsonl
//! cargo run -p pir-builtin-mode --example plan_probe -- read  /tmp/s.jsonl
//! ```

use std::path::PathBuf;

use pir_builtin_mode::plan_file::{plan_path, PlanFile, PlanTask, PlanTaskStatus};

fn main() {
    let mut args = std::env::args().skip(1);
    let command = args.next().unwrap_or_default();
    let session = PathBuf::from(args.next().unwrap_or_default());
    if session.as_os_str().is_empty() {
        eprintln!("usage: plan_probe <write|read> <session.jsonl>");
        std::process::exit(2);
    }
    let path = plan_path(&session);

    match command.as_str() {
        "write" => {
            let mut plan = PlanFile::submitted(
                "1. split the plugin\n2. give plan a panel\n3. update the docs",
                vec!["cargo test".to_owned(), "cargo clippy".to_owned()],
                vec![
                    PlanTask::new(1, "split the plugin"),
                    PlanTask::new(2, "give plan a panel"),
                    PlanTask::new(3, "update the docs"),
                ],
                Some("plan-7".to_owned()),
            );
            // One step already done, so the round trip exercises status too.
            plan.tasks[0].status = PlanTaskStatus::Done;
            if let Err(error) = plan.write(&path) {
                eprintln!("write failed: {error}");
                std::process::exit(1);
            }
            println!("{}", path.display());
        }
        "read" => match PlanFile::read(&path) {
            Ok(None) => println!("absent"),
            Ok(Some(plan)) => {
                let (done, total) = plan.progress();
                let value = serde_json::json!({
                    "plan": plan.plan,
                    "progress": [done, total],
                    "approval": plan.approval,
                    "tasks": plan.tasks.iter().map(|task| serde_json::json!({
                        "id": task.id,
                        "subject": task.subject,
                        "status": task.status.label(),
                    })).collect::<Vec<_>>(),
                });
                println!("{value}");
            }
            Err(error) => println!("refused: {error}"),
        },
        other => {
            eprintln!("unknown command `{other}`");
            std::process::exit(2);
        }
    }
}

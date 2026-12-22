use super::*;

/// Build a [`panel::UsageLine`] from the worker rows and the main-agent ledger.
pub(crate) fn usage_line_from(
    workers: &[panel::WorkerLine],
    main: journal::MainUsage,
    context_tokens: Option<u64>,
    context_window: Option<u64>,
) -> panel::UsageLine {
    let mut line = panel::UsageLine {
        main_tokens: main.tokens(),
        context_tokens,
        context_window,
        ..panel::UsageLine::default()
    };
    line.input = main.input;
    line.output = main.output;
    line.cache_read = main.cache_read;
    line.cache_write = main.cache_write;
    line.cost = main.cost;
    line.turns = main.turns;
    for worker in workers {
        line.worker_tokens = line.worker_tokens.saturating_add(worker.tokens);
        line.input = line.input.saturating_add(worker.input);
        line.output = line.output.saturating_add(worker.output);
        line.cache_read = line.cache_read.saturating_add(worker.cache_read);
        line.cache_write = line.cache_write.saturating_add(worker.cache_write);
        line.cost += worker.cost;
        line.turns = line.turns.saturating_add(worker.turns);
    }
    line
}

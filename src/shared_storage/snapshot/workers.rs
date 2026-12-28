//! Shared concurrency limit for capture and installation. The calling
//! thread does work too. No helper waits for a jobserver token.
use std::sync::Mutex;
use std::sync::atomic::{AtomicBool, Ordering};
use std::thread;

use anyhow::ensure;

use crate::context::JobsConfig;
use crate::{CargoResult, GlobalContext};

#[derive(Clone, Copy)]
pub(super) struct Workers<'a> {
    limit: usize,
    client: Option<&'a jobserver::Client>,
}

impl<'a> Workers<'a> {
    pub(super) fn new(gctx: &'a GlobalContext) -> CargoResult<Self> {
        let workers = gctx
            .get::<Option<u32>>(["virtual-paths", "workers"])?
            .unwrap_or(1);
        ensure!(
            (1..=4).contains(&workers),
            "virtual-paths.workers must be between 1 and 4"
        );
        let mut limit = workers as usize;
        if limit > 1 {
            let cpus = thread::available_parallelism().map_or(1, |n| n.get());
            let jobs = match &gctx.build_config()?.jobs {
                Some(JobsConfig::Integer(n)) if *n < 0 => cpus.saturating_add_signed(*n as isize),
                Some(JobsConfig::Integer(n)) => *n as usize,
                _ => cpus,
            };
            limit = limit.min(cpus).min(jobs).max(1);
        }
        Ok(Self {
            limit,
            client: gctx.jobserver_from_env(),
        })
    }

    pub(super) fn parallel(self) -> bool {
        self.limit > 1
    }

    pub(super) fn run<I, R>(
        self,
        operation: &'static str,
        items: I,
        process: impl Fn(I::Item, &mut R) -> CargoResult<()> + Sync,
    ) -> CargoResult<Vec<R>>
    where
        I: ExactSizeIterator + Send,
        R: Default + Send,
    {
        let files = items.len();
        let count = self.limit.min(files);
        if count < 2 {
            let mut work = R::default();
            for item in items {
                process(item, &mut work)?;
            }
            return Ok(vec![work]);
        }
        let queue = Mutex::new(items);
        let cancelled = AtomicBool::new(false);
        let drain = || -> CargoResult<R> {
            let mut work = R::default();
            while !cancelled.load(Ordering::Relaxed) {
                let Some(item) = queue.lock().unwrap().next() else {
                    break;
                };
                process(item, &mut work)
                    .inspect_err(|_| cancelled.store(true, Ordering::Relaxed))?;
            }
            Ok(work)
        };
        thread::scope(|scope| {
            let mut helpers = Vec::new();
            for _ in 1..count {
                let token = if let Some(client) = self.client {
                    let Ok(Some(token)) = client.try_acquire() else {
                        break;
                    };
                    Some(token)
                } else {
                    None
                };
                let Ok(worker) = thread::Builder::new().spawn_scoped(scope, drain) else {
                    break;
                };
                helpers.push((token, worker));
            }
            tracing::debug!(
                workers = helpers.len() + 1,
                files,
                operation,
                "virtual snapshot workers"
            );
            let mut work = vec![drain()?];
            for (_token, worker) in helpers {
                work.push(worker.join().unwrap()?);
            }
            Ok(work)
        })
    }
}

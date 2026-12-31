//! drives the real app through what a person does with it, in temporary repositories and out of sight
//! `cargo test --test journeys` goes through all of it, and names after `--` pick journeys

mod app;
mod journey;
mod journeys;
mod screen;
mod stage;
mod words;
mod world;

use {
	app::App,
	journey::Journey,
	stage::Stage,
	std::{
		env, io, iter,
		process::ExitCode,
		sync::atomic::{AtomicUsize, Ordering},
		thread,
		time::Instant,
	},
	world::Hash,
};

/// how many journeys are on their way at once
const TOGETHER: usize = 8;

fn main() -> ExitCode {
	let start = Instant::now();
	if env::var_os(App::ROLE).is_some() {
		Stage::run();
		return ExitCode::SUCCESS;
	}
	let picked = env::args().skip(1).collect::<Vec<_>>();
	let journeys = Journey::AREAS.iter().copied().flatten();
	let mut journeys = journeys
		.flat_map(|journey| {
			let again = journey.sha256.then_some((journey, Hash::Sha256));
			iter::once((journey, Hash::Sha1)).chain(again)
		})
		.collect::<Vec<_>>();

	for name in &picked {
		if !journeys.iter().any(|(journey, hash)| journey.title(*hash) == *name) {
			println!("no journey is called {name:?}");
			return ExitCode::FAILURE;
		}
	}

	journeys.retain(|(journey, hash)| picked.is_empty() || picked.contains(&journey.title(*hash)));

	let (next, passed, failed) = (AtomicUsize::new(0), AtomicUsize::new(0), AtomicUsize::new(0));
	let (done, total) = (AtomicUsize::new(0), journeys.len());
	println!("0/{total}");

	thread::scope(|scope| {
		for _ in 0..TOGETHER {
			scope.spawn(|| {
				while let Some((journey, hash)) = journeys.get(next.fetch_add(1, Ordering::Relaxed)) {
					let mut failures = String::new();
					for (step, found) in journey.travel(*hash) {
						let count = if found.is_ok() { &passed } else { &failed };
						count.fetch_add(1, Ordering::Relaxed);
						if let Err(failure) = found {
							failures.push_str(&format!("\n       {step}: {}", failure.0));
						}
					}
					let sign = match failures.is_empty() {
						true => "\x1B[42m\x1B[37m OK \x1B[0m    ",
						false => "\x1B[41m\x1B[37m FAILED \x1B[0m",
					};
					// one journey at a time, or the tally could count backwards
					let _alone = io::stdout().lock();
					let done = done.fetch_add(1, Ordering::Relaxed) + 1;
					println!("\x1B[1A\x1B[2K{sign} {}{failures}\n{done}/{total}", journey.title(*hash));
				}
			});
		}
	});

	let (passed, failed) = (passed.into_inner(), failed.into_inner());

	println!("{passed} steps passed, {failed} failed, finished in {}s", Instant::now().duration_since(start).as_secs());

	match failed == 0 && passed > 0 {
		true => ExitCode::SUCCESS,
		false => ExitCode::FAILURE,
	}
}

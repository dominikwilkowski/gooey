use {
	super::diff_row::DiffRow,
	gpui::{AppContext, Context, HighlightStyle, Task, rgb},
	gpui_component::Theme,
	std::{
		ffi::OsStr,
		iter::once,
		ops::Range,
		path::Path,
		sync::{Arc, LazyLock, Mutex, PoisonError},
		time::{Duration, Instant},
	},
	syntect::parsing::{
		ParseState, Regex, Scope, ScopeStack, ScopeStackOp, SyntaxReference, SyntaxSet, SyntaxSetBuilder,
		syntax_definition::Pattern,
	},
	two_face::syntax::extra_newlines,
};

/// the languages as they come, unpacked and repaired at the first use, which takes a moment and belongs in the
/// background
/// no file is colored with these, so that they stay as small as they come
static LANGUAGES: LazyLock<SyntaxSet> = LazyLock::new(Endless::repaired);

static RULES: Mutex<Rules> = Mutex::new(Rules { syntaxes: None, built: Vec::new() });

/// the languages, each with the rules that are built of it at its first use and that stay in memory with it
#[derive(Default)]
struct Rules {
	/// a copy of the languages for the rules to be built in
	syntaxes: Option<Arc<SyntaxSet>>,
	/// the languages that files were colored in
	built: Vec<Scope>,
}

impl Rules {
	/// the languages whose rules are kept at a time
	/// those of typescript alone take 110 mb and those of 128 languages 990 mb, while a fresh copy of the languages
	/// takes a quarter of a millisecond
	const LIMIT: usize = 3;

	/// the languages and the place in its own where a file begins, and nothing for plain text or an unknown language
	/// one language more than the limit leaves all rules behind, for those who still work with them
	fn of(&mut self, path: &Path, first_line: &str) -> Option<(Arc<SyntaxSet>, ParseState)> {
		let scope = Shading::syntax(&self.syntaxes(), path, first_line)?.scope;
		if !self.built.contains(&scope) {
			if self.built.len() == Self::LIMIT {
				*self = Self::default();
			}
			self.built.push(scope);
		}
		let syntaxes = self.syntaxes();
		let state = ParseState::new(Shading::syntax(&syntaxes, path, first_line)?);
		Some((syntaxes, state))
	}

	fn syntaxes(&mut self) -> Arc<SyntaxSet> {
		let syntaxes = self.syntaxes.get_or_insert_with(|| Arc::new(LANGUAGES.clone()));
		Arc::clone(syntaxes)
	}
}

/// rules that look at the same place of a line for ever or for many seconds, which nothing can stop from outside
struct Endless {
	/// how the names of the contexts begin that have the rule
	context: &'static str,
	rule: &'static str,
	repaired: &'static str,
}

impl Endless {
	const ALL: [Self; 6] = [
		// javascript takes the slash of a comment that goes on in the next line for a division
		Self { context: "#anon_expression-statement-end", rule: r"(?! \+\+ | -- )", repaired: r"(?! \+\+ | -- | /[/*] )" },
		// scala looks at a sign that fits nowhere again and again, and now goes past it
		Self { context: "#anon_single-type-expression-tail", rule: r"(?=\S)", repaired: r"\S" },
		Self { context: "#anon_class-type-parameter-list", rule: r"(?=\S)", repaired: r"\S" },
		// systemverilog asks at each place again for the end of a text without a line feed, which no line has here
		Self { context: "#anon_main_", rule: r"*(?m:$)(?!\n)", repaired: r"(?m:$)(?!\n)" },
		// viml asks at each place again for the end of the line, where there is nothing to color
		Self { context: "variable", rule: r"|@|(?m:$)|&(?!&)", repaired: r"|@|&(?!&)" },
		// terraform looks for the brace behind every part of a name, which the whole name has too
		Self { context: "block", rule: r"[\p{L}\p{N}_-]*\b", repaired: r"(?>[\p{L}\p{N}_-]*\b)" },
	];

	fn repaired() -> SyntaxSet {
		let mut languages = SyntaxSetBuilder::new();
		// the languages point at each other by their places, so all of them stay in their order
		for syntax in extra_newlines().into_builder().syntaxes() {
			let mut syntax = syntax.clone();
			for (name, context) in &mut syntax.contexts {
				let endless = Self::ALL.iter();
				let endless = endless.filter(|endless| name.starts_with(endless.context));
				for Self { rule, repaired, .. } in endless {
					for pattern in &mut context.patterns {
						if let Pattern::Match(found) = pattern {
							found.regex = Regex::new(found.regex.regex_str().replace(rule, repaired));
						}
					}
				}
			}
			languages.add(syntax);
		}
		languages.build()
	}
}

/// what a piece of code is, which gives it its color
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Shade {
	Comment,
	Keyword,
	String,
	Number,
	Type,
	Function,
}

impl Shade {
	/// how the languages name their pieces, where the first one that a name begins with counts
	/// one without a shade keeps the code plain, such as code inside a string
	const NAMES: [(&str, Option<Self>); 31] = [
		("comment", Some(Self::Comment)),
		("source.regexp", Some(Self::String)),
		("source", None),
		("meta.template.expression", None),
		("meta.group.expansion.command", None),
		("variable.parameter", None),
		("string", Some(Self::String)),
		("constant.character", Some(Self::String)),
		("markup.raw", Some(Self::String)),
		("markup.underline.link", Some(Self::String)),
		("constant.numeric", Some(Self::Number)),
		("constant.language", Some(Self::Number)),
		("constant.other.color", Some(Self::Number)),
		("constant.other.datetime", Some(Self::Number)),
		("keyword.other.unit", Some(Self::Number)),
		("storage.type.numeric", Some(Self::Number)),
		("storage.type.go", Some(Self::Type)),
		("storage.type.buildin", Some(Self::Type)),
		("support.type", Some(Self::Type)),
		("support.class", Some(Self::Type)),
		("entity.other.inherited-class", Some(Self::Type)),
		("entity.name.function", Some(Self::Function)),
		("entity.type.function", Some(Self::Function)),
		("support.function", Some(Self::Function)),
		("support.macro", Some(Self::Function)),
		("variable.function", Some(Self::Function)),
		("entity.name.tag", Some(Self::Keyword)),
		("entity.name", Some(Self::Type)),
		("keyword", Some(Self::Keyword)),
		("storage", Some(Self::Keyword)),
		("variable.language", Some(Self::Keyword)),
	];

	/// the color on a light and on a dark background
	pub const fn colors(self) -> (u32, u32) {
		match self {
			Self::Comment => (0x595959, 0xa5a5c0),
			Self::Keyword => (0x0433ff, 0x9cc2ff),
			Self::String => (0x036a07, 0xa3e09f),
			Self::Number => (0xb80509, 0xf0bd2e),
			Self::Type => (0x673ab7, 0xd3b4fa),
			Self::Function => (0x0000a2, 0xb3c5f3),
		}
	}

	pub fn style(self, theme: &Theme) -> HighlightStyle {
		let (light, dark) = self.colors();
		HighlightStyle { color: Some(rgb(if theme.is_dark() { dark } else { light }).into()), ..HighlightStyle::default() }
	}

	/// the shade of the innermost name that has one, or that keeps the code plain
	fn of(code: &str, scopes: &ScopeStack) -> Option<Self> {
		static NAMES: LazyLock<Vec<(Scope, Option<Shade>)>> = LazyLock::new(|| {
			let names = Shade::NAMES.into_iter();
			let names = names.filter_map(|(name, shade)| Some((Scope::new(name).ok()?, shade)));
			names.collect()
		});
		let shade = |scope: &Scope| {
			let mut names = NAMES.iter();
			let (_, shade) = names.find(|(name, _)| name.is_prefix_of(*scope))?;
			Some(*shade)
		};
		let (innermost, around) = scopes.as_slice().split_last()?;
		// the languages call their operators keywords too, so a sign of its own is none
		// a sign inside a longer name, such as `$1`, keeps the color of the name
		let is_word = code.contains(char::is_alphanumeric);
		let own = shade(innermost).filter(|shade| is_word || *shade != Some(Self::Keyword));
		own.or_else(|| around.iter().rev().find_map(shade))?
	}
}

/// the shades of one line from left to right, in bytes of the line as it is drawn, with its tabs as spaces
pub type Shades = Vec<(Range<usize>, Shade)>;

/// goes through a file from its top, and each step gives the shades of the next lines, one list for each line
/// it can end before the last line, and the lines after that are plain
pub struct Shading {
	/// every line with a line feed, which the rules of the languages ask for
	text: String,
	/// where the next line begins
	at: usize,
	/// its own, because the rules of a language are left behind when files in others are shown
	syntaxes: Arc<SyntaxSet>,
	state: ParseState,
	scopes: ScopeStack,
	was_slow: bool,
	/// its own, because a test has every batch be a slow one
	patience: Duration,
}

impl Shading {
	/// a larger file would keep a core busy for seconds, for text that nobody reads to its end
	pub const FILE_LIMIT: usize = 1024 * 1024;
	const LINE_LIMIT: usize = DiffRow::DRAWN;
	/// each color is a piece that is shaped by itself, so a line of many takes long to draw, and no window has
	/// room for more than these
	const SHADES_LIMIT: usize = 300;
	const BATCH: usize = 16 * 1024;
	/// lines that are made for it can keep a core busy for minutes, so a batch ends here and a file goes plain at the second one
	/// the first one can be a language that builds its rules, which takes that long on a busy mac
	const PATIENCE: Duration = Duration::from_secs(1);
	/// the spaces that are drawn for a tab
	const TAB: usize = DiffRow::TAB.len();

	/// takes the lines as the file has them, with their tabs and without their ends
	/// there is nothing for plain text, an unknown language or a file above the limit
	pub fn of(path: &Path, lines: &[impl AsRef<str>]) -> Option<Self> {
		let sizes = lines.iter().map(|line| line.as_ref().len() + 1);
		let size = sizes.sum::<usize>();
		if size > Self::FILE_LIMIT {
			return None;
		}
		let first_line = Self::unmarked(lines.first()?.as_ref());
		let mut rules = RULES.lock().unwrap_or_else(PoisonError::into_inner);
		let (syntaxes, state) = rules.of(path, first_line)?;
		let mut text = String::with_capacity(size);
		for line in lines {
			text.push_str(line.as_ref());
			text.push('\n');
		}
		Some(Self { text, at: 0, syntaxes, state, scopes: ScopeStack::new(), was_slow: false, patience: Self::PATIENCE })
	}

	/// takes the steps of a coloring away from the window, so that the text never waits, and hands over what each found
	pub fn in_background<View: 'static, Steps: Iterator<Item: Send> + Send + 'static>(
		steps: impl Future<Output = Option<Steps>> + Send + 'static,
		cx: &mut Context<View>,
		take: impl Fn(&mut View, Steps::Item) + 'static,
	) -> Task<()> {
		cx.spawn(async move |this, cx| {
			let first = cx.background_spawn(async move {
				let mut steps = steps.await?;
				Some((steps.next()?, steps))
			});
			let mut step = first.await;
			while let Some((batch, mut steps)) = step {
				let taken = this.update(cx, |this, cx| {
					take(this, batch);
					cx.notify();
				});
				// the view may be gone by now, and then nobody needs the rest
				if taken.is_err() {
					return;
				}
				let next = cx.background_spawn(async move { Some((steps.next()?, steps)) });
				step = next.await;
			}
		})
	}

	/// gives back the memory of the rules, which are built again for the next file
	pub fn forget_rules() {
		*RULES.lock().unwrap_or_else(PoisonError::into_inner) = Rules::default();
	}

	/// the first line of a file without the mark of the byte order, which some programs put in front of a file
	/// it is still drawn, and with it the rules color a script, markdown and toml wrongly
	fn unmarked(first_line: &str) -> &str {
		first_line.strip_prefix('\u{feff}').unwrap_or(first_line)
	}

	fn syntax<'a>(syntaxes: &'a SyntaxSet, path: &Path, first_line: &str) -> Option<&'a SyntaxReference> {
		let name = path.file_name().and_then(OsStr::to_str).unwrap_or_default();
		// one for a purpose of its own is named after it behind a dot
		let name = match name.split('.').next() {
			Some("Dockerfile" | "Containerfile") => "Dockerfile",
			_ => name,
		};
		let ending = path.extension().and_then(OsStr::to_str).unwrap_or_default();
		let ending = match ending {
			"jsx" => "tsx",
			"mjs" | "cjs" => "js",
			"jsonc" => "json",
			"plist" => "xml",
			_ => ending,
		};
		let first_line = &first_line[..first_line.floor_char_boundary(Self::LINE_LIMIT)];
		syntaxes
			.find_syntax_by_extension(name)
			.or_else(|| syntaxes.find_syntax_by_extension(ending))
			.or_else(|| syntaxes.find_syntax_by_first_line(first_line))
			.filter(|syntax| syntax.name != syntaxes.find_syntax_plain_text().name)
	}

	fn shades(line: &str, syntaxes: &SyntaxSet, state: &mut ParseState, scopes: &mut ScopeStack) -> Shades {
		let Ok(operations) = state.parse_line(line, syntaxes) else {
			return Vec::new();
		};
		let line = line.trim_end_matches('\n');
		let end = once((line.len(), ScopeStackOp::Noop));
		let mut shades = Shades::new();
		let (mut read, mut drawn) = (0, 0);
		for (place, operation) in operations.into_iter().chain(end) {
			// nothing in syntect promises that the places only go forward, and a wrong range would stop the app
			let code = line.get(read..place.min(line.len())).unwrap_or_default();
			let start = drawn;
			read += code.len();
			drawn += code.len() + code.matches('\t').count() * (Self::TAB - 1);
			if let Some(shade) = Shade::of(code, scopes)
				&& start < drawn
			{
				match shades.last_mut() {
					Some((range, last)) if range.end == start && *last == shade => {
						range.end = drawn;
					}
					_ => shades.push((start..drawn, shade)),
				}
			}
			// a language that brings back names it never put away has none to bring back
			let _ = scopes.apply(&operation);
		}
		shades.truncate(Self::SHADES_LIMIT);
		shades
	}
}

impl Iterator for Shading {
	type Item = Vec<Shades>;

	fn next(&mut self) -> Option<Self::Item> {
		let start = self.at;
		let mut batch = Vec::new();
		let began = Instant::now();
		for line in self.text[start..].split_inclusive('\n') {
			if self.at - start >= Self::BATCH {
				break;
			}
			let code = match self.at {
				0 => Self::unmarked(line),
				_ => line,
			};
			let mark = line.len() - code.len();
			self.at += line.len();
			batch.push(match line.len() - 1 > Self::LINE_LIMIT {
				true => Vec::new(),
				false => {
					let (state, scopes) = (&mut self.state, &mut self.scopes);
					let mut shades = Self::shades(code, &self.syntaxes, state, scopes);
					for (range, _) in &mut shades {
						*range = range.start + mark..range.end + mark;
					}
					shades
				}
			});
			if began.elapsed() > self.patience {
				if self.was_slow {
					self.at = self.text.len();
				}
				self.was_slow = true;
				break;
			}
		}
		(!batch.is_empty()).then_some(batch)
	}
}

#[cfg(test)]
mod tests {
	use {
		super::{Endless, Rules, Shade, Shades, Shading},
		crate::sandbox::Random,
		rustix::time::{ClockId, clock_gettime},
		std::{
			iter,
			path::Path,
			sync::{Arc, mpsc},
			thread,
			time::Duration,
		},
		syntect::parsing::{Regex, Scope, syntax_definition::Pattern},
	};

	/// a piece of code and what it is
	type Piece = (&'static str, Shade);

	/// the stack that macos gives the threads in the background
	const SMALL_STACK: usize = 512 * 1024;

	impl Shading {
		fn all(name: &str, lines: &[impl AsRef<str>]) -> Option<Vec<Shades>> {
			Some(Self::of(Path::new(name), lines)?.flatten().collect())
		}

		/// the pieces of a text as they are drawn, with their shades
		fn pieces(name: &str, text: &str) -> Vec<(String, Shade)> {
			let lines = text.split('\n').collect::<Vec<_>>();
			let shades = Self::all(name, &lines).unwrap_or_default();
			let shades = lines.iter().zip(shades);
			let pieces = shades.flat_map(|(line, shades)| {
				let drawn = line.replace('\t', "    ");
				let pieces = shades.into_iter();
				pieces.map(move |(range, shade)| (String::from(&drawn[range]), shade))
			});
			pieces.collect()
		}

		/// how long this thread has been at work, by a clock that stands still while the mac has other programs run
		fn worked() -> Duration {
			let worked = clock_gettime(ClockId::ThreadCPUTime);
			Duration::try_from(worked).expect("a time that only goes forward")
		}

		/// the seconds of work that a file kept a thread at, for each of its steps
		fn seconds(name: &str, lines: &[String]) -> Vec<f32> {
			// the rules of a language are built at its first use, which does not count here
			let short = lines.iter().map(|line| line.get(..9).unwrap_or(line));
			Self::all(name, &short.take(3).collect::<Vec<_>>());
			let mut shading = Self::of(Path::new(name), lines).expect("a known language");
			let steps = iter::from_fn(|| {
				let began = Self::worked();
				shading.next()?;
				Some((Self::worked() - began).as_secs_f32())
			});
			steps.collect()
		}

		fn on_small_stack(work: impl FnOnce() + Send + 'static) {
			let thread = thread::Builder::new().stack_size(SMALL_STACK).spawn(work);
			let outcome = thread.expect("a thread").join();
			assert!(outcome.is_ok());
		}
	}

	#[test]
	fn shades_test_a_rule_of_a_language_that_does_not_build() {
		Shading::on_small_stack(|| {
			let mut count = 0;
			for syntax in Endless::repaired().into_builder().syntaxes() {
				let name = &syntax.name;
				let first_line = syntax.first_line_match.iter();
				let mut rules = first_line.cloned().collect::<Vec<_>>();
				for (context, content) in &syntax.contexts {
					// there the parser takes a rule as it stands, and a reference to nothing does not build
					let is_bare = ["main", "__start", "__main", "prototype"];
					let is_bare = is_bare.contains(&context.as_str());
					assert!(!is_bare || !content.uses_backrefs, "{name} {context}");
					for pattern in &content.patterns {
						let Pattern::Match(rule) = pattern else {
							continue;
						};
						let text = rule.regex.regex_str();
						if !rule.has_captures {
							rules.push(String::from(text));
							continue;
						}
						// what the file has in the place of a reference, which can be nothing
						for found in ["word", "", r"\*\(\[\{\\\|\-\#\ \&\~"] {
							let filled = (0..10).fold(String::from(text), |text, group| text.replace(&format!("\\{group}"), found));
							rules.push(filled);
						}
					}
				}
				for rule in rules {
					let failure = Regex::try_compile(&rule);
					assert!(failure.is_none(), "{name}: {rule} {failure:?}");
					count += 1;
				}
			}
			assert!(count > 20_000, "only {count} rules were looked at");
		});
	}

	#[test]
	fn repaired_test_lines_that_never_end() {
		let cases = [
			("a.js", "x\n  /* why\n  so */ let y"),
			("a.js", "return x /*\n*/ let y"),
			("a.mjs", "a() // why\n  /**\n */ let y"),
			("a.html", "<script>\nx /* why\nso */ let y\n</script>"),
			("a.vue", "<script>\nx /* why\nso */ let y\n</script>"),
			("a.md", "```js\nx /* why\nso */ let y\n```"),
			("a.scala", ":t@|\nclass Y @|"),
		];
		let (sender, receiver) = mpsc::channel();
		thread::spawn(move || {
			for (name, text) in cases {
				let pieces = Shading::pieces(name, text);
				sender.send((name, pieces)).expect("a test that listens");
			}
		});
		for _ in 0..cases.len() {
			let outcome = receiver.recv_timeout(Duration::from_secs(60));
			let (name, pieces) = outcome.expect("a line that ends");
			if name != "a.scala" {
				let keyword = (String::from("let"), Shade::Keyword);
				assert!(pieces.contains(&keyword), "{name}: {pieces:?}");
				let comment = pieces.iter().any(|(code, shade)| code.starts_with("/*") && *shade == Shade::Comment);
				assert!(comment, "{name}: {pieces:?}");
			}
		}
	}

	#[test]
	fn of_test_names_that_no_language_has() {
		let builder = Endless::repaired().into_builder();
		let mut used = Vec::new();
		for syntax in builder.syntaxes() {
			used.push(syntax.scope);
			for context in syntax.contexts.values() {
				used.extend(&context.meta_scope);
				used.extend(&context.meta_content_scope);
				for pattern in &context.patterns {
					if let Pattern::Match(rule) = pattern {
						used.extend(&rule.scope);
						let captures = rule.captures.iter().flatten();
						used.extend(captures.flat_map(|(_, scopes)| scopes));
					}
				}
			}
		}
		for (name, _) in Shade::NAMES {
			let scope = Scope::new(name).expect("a name that can be read");
			let is_used = used.iter().any(|used| scope.is_prefix_of(*used));
			assert!(is_used, "{name}");
		}
	}

	#[test]
	fn syntax_test_a_language_that_is_not_known_by_its_file() {
		let files = [
			("src/main.rs", "fn main() {}", "fn"),
			("a.ts", "const x = 1", "const"),
			("a.tsx", "const x = <a/>", "const"),
			("a.swift", "func add() {}", "func"),
			("a.kt", "fun add() {}", "fun"),
			("a.go", "package main", "package"),
			("a.py", "def add(): pass", "def"),
			("a.rb", "def add; end", "def"),
			("a.sh", "if true; then x; fi", "if"),
			("a.toml", "name = 1", "name"),
			("a.yaml", "name: 1", "name"),
			("a.yml", "name: 1", "name"),
			("deep/Dockerfile", "FROM rust AS build", "FROM"),
			// one for a purpose of its own, which begins with a comment that tells nothing
			("Dockerfile.dev", "# syntax=docker/dockerfile:1\nFROM rust", "FROM"),
			("deep/Dockerfile.anything", "# why\nFROM rust", "FROM"),
			("Containerfile", "# why\nFROM rust", "FROM"),
			("a.sql", "SELECT x FROM y", "SELECT"),
			("a.md", "```rust\nfn main() {}\n```", "fn"),
			("a.css", "body { top: 0 }", "body"),
			("a.html", "<body></body>", "body"),
			("a.vue", "<script>const x = 1</script>", "const"),
			("a.lua", "local x = 1", "local"),
			("a.zig", "const x = 1;", "const"),
			("a.nix", "let x = 1; in x", "let"),
			("a.js", "const x = 1", "const"),
			("a.jsx", "const x = <a/>", "const"),
			("a.mjs", "const x = 1", "const"),
			("a.cjs", "const x = 1", "const"),
			("a.mts", "const x = 1", "const"),
			("a.cts", "const x = 1", "const"),
			("a.plist", "<plist></plist>", "plist"),
			("Makefile", "ifeq (a,a)\nendif", "ifeq"),
			("Cargo.lock", "version = 4", "version"),
			(".zshrc", "if true; then x; fi", "if"),
			// only the first line tells
			("run", "#!/bin/bash\nif true; then x; fi", "if"),
			("MAIN.RS", "fn main() {}", "fn"),
		];
		for (name, text, word) in files {
			let pieces = Shading::pieces(name, text);
			let expected = (String::from(word), Shade::Keyword);
			assert!(pieces.contains(&expected), "{name}: {pieces:?}");
		}
		let pieces = Shading::pieces("a.jsonc", "{ // why\n\"a\": null }");
		assert_eq!(pieces.first(), Some(&(String::from("// why"), Shade::Comment)));
	}

	#[test]
	fn of_test_files_without_a_language() {
		let long = "é".repeat(Shading::LINE_LIMIT);
		for (name, line) in [
			("notes.txt", "if x"),
			("LICENSE", "if x"),
			("a.unheard", "if x"),
			("Dockerfiles", "# why"),
			("", ""),
			("..", "if x"),
			// a cut in the middle of a letter
			("a", &long),
			("a", &long[2..]),
			("a", &format!("a{long}")),
			// only the part that is drawn is looked at
			("a", &format!("#!{long}/bash")),
		] {
			assert!(Shading::all(name, &[line]).is_none(), "{name}");
		}
		assert!(Shading::all("a.rs", &[""; 0]).is_none());
		assert_eq!(Shading::all("a.rs", &[""]), Some(vec![Vec::new()]));
	}

	#[test]
	fn of_test_rules_of_languages_that_were_looked_at_before() {
		let mut rules = Rules::default();
		let mut of = |name: &str| {
			let begun = rules.of(Path::new(name), "");
			begun.map(|(syntaxes, _)| syntaxes)
		};
		let first = of("a.rs").expect("a known language");
		// three languages share what is built of them, in however many files, and an unknown one is none
		for name in ["a.toml", "b.rs", "a.md", "b.toml", "a.rs"] {
			assert!(of("a.unheard").is_none());
			let syntaxes = of(name).expect("a known language");
			assert!(Arc::ptr_eq(&syntaxes, &first), "{name}");
		}
		// the fourth one begins anew, and a file that is still worked on keeps its rules for that long
		let fourth = of("a.sh").expect("a known language");
		assert!(!Arc::ptr_eq(&fourth, &first));
		let left = Arc::downgrade(&first);
		assert!(left.upgrade().is_some());
		drop(first);
		assert!(left.upgrade().is_none());
		for name in ["a.rs", "a.toml", "b.sh"] {
			let syntaxes = of(name).expect("a known language");
			assert!(Arc::ptr_eq(&syntaxes, &fourth), "{name}");
		}
		let seventh = of("a.md").expect("a known language");
		assert!(!Arc::ptr_eq(&seventh, &fourth));
	}

	#[test]
	fn next_test_a_mark_of_the_byte_order_in_front_of_a_file() {
		for (name, first) in [
			("a.sh", "#!/bin/bash"),
			("a.sh", "if a; then b; fi"),
			("a.md", "# a"),
			("a.toml", "[a]"),
			("a.rs", "fn a() {}"),
			// only the first line tells
			("run", "#!/bin/bash"),
		] {
			let second = "a = \"b\"";
			let plain = Shading::all(name, &[first, second]).expect("a known language");
			assert!(!plain[0].is_empty(), "{name} {first}");
			let marked = format!("\u{feff}{first}");
			let moved = plain[0].iter();
			let moved = moved.map(|(range, shade)| (range.start + 3..range.end + 3, *shade));
			let expected = vec![moved.collect(), plain[1].clone()];
			assert_eq!(Shading::all(name, &[&marked, second]), Some(expected), "{name} {first}");
		}
	}

	#[test]
	fn of_test_pieces_that_look_like_something_else() {
		let texts: [(&str, &str, &[Piece]); 14] = [
			(
				"a.rs",
				"let x = \"fn // 1\"; // let \"y\"",
				&[("let", Shade::Keyword), ("\"fn // 1\"", Shade::String), ("// let \"y\"", Shade::Comment)],
			),
			(
				"a.rs",
				"struct Point; fn add(x: i64) -> Point { 1_000.5 }",
				&[
					("struct", Shade::Keyword),
					("Point", Shade::Type),
					("fn", Shade::Keyword),
					("add", Shade::Function),
					("i64", Shade::Keyword),
					("1_000.5", Shade::Number),
				],
			),
			// code inside a string is code, with its brackets
			(
				"a.ts",
				"`a ${add(1, b)} c`",
				&[("`a ", Shade::String), ("add", Shade::Function), ("1", Shade::Number), (" c`", Shade::String)],
			),
			(
				"a.py",
				"f\"a {b + 1} c\"",
				&[("f", Shade::Keyword), ("\"a ", Shade::String), ("1", Shade::Number), (" c\"", Shade::String)],
			),
			("a.kt", "\"a ${b} c\"", &[("\"a ", Shade::String), (" c\"", Shade::String)]),
			(
				"a.sh",
				"echo \"a $(date +x) b\"",
				&[("echo", Shade::Function), ("\"a ", Shade::String), ("date", Shade::Function), (" b\"", Shade::String)],
			),
			// an operator is a keyword only where it is a word
			("a.py", "a and not b == c", &[("and", Shade::Keyword), ("not", Shade::Keyword)]),
			("a.ts", "typeof a === b && (() => c)", &[("typeof", Shade::Keyword)]),
			// a sign inside a longer name has the color of the name
			("a.pl", "$1;", &[("$1", Shade::Keyword)]),
			("a.toml", "a = 2020-01-02", &[("a", Shade::Keyword), ("2020-01-02", Shade::Number)]),
			// the signs of an expression in a string stay a part of it
			("a.js", "x = /b+c/", &[("/b+c/", Shade::String)]),
			("a.py", "r\"b+c\"", &[("r", Shade::Keyword), ("\"b+c\"", Shade::String)]),
			("a.css", "a { top: 1.5em }", &[("a", Shade::Keyword), ("top", Shade::Type), ("1.5em", Shade::Number)]),
			// the text around the code of another language does not reach into it
			("a.md", "`a` b\n```rust\nlet x = y;\n```", &[("`a`", Shade::String), ("let", Shade::Keyword)]),
		];
		for (name, text, expected) in texts {
			let expected = expected.iter();
			let expected = expected.map(|(piece, shade)| (String::from(*piece), *shade));
			let expected = expected.collect::<Vec<_>>();
			assert_eq!(Shading::pieces(name, text), expected, "{text}");
		}
	}

	#[test]
	fn shades_test_tabs() {
		let line = "\tlet\tx = \"a\tb\"; // é\tc";
		let expected = vec![(4..7, Shade::Keyword), (15..23, Shade::String), (25..35, Shade::Comment)];
		assert_eq!(Shading::all("a.rs", &[line]), Some(vec![expected]));

		// an end behind tabs, without which the rest of the script would be a string
		let script = "cat <<-EOF\n\tif\n\t\tEOF\nif true; then x; fi";
		let pieces = Shading::pieces("a.sh", script);
		assert!(pieces.contains(&(String::from("if"), Shade::Keyword)), "{pieces:?}");
		assert!(pieces.contains(&(String::from("    if"), Shade::String)), "{pieces:?}");
	}

	#[test]
	fn shades_test_ranges_that_would_stop_the_app() {
		const PARTS: [&str; 52] = [
			"\"", "'", "`", "\"\"\"", "/*", "*/", "//", "#", "<!--", "-->", "<<-EOF", "EOF", "\t", "é", "🦀", "\u{fffd}",
			"\0", "${", "#{", "{{", "}", "(", ")", "[", "]", "{", "<", ">", "</", "fn", "class", "if", "end", "=", "=>", ":",
			";", "\\", "\r", "0x1f", "1.5e3", "x", "@", "|", "```rust", "```", "- ", " ", "<script>", "r#\"", "/",
			"\u{feff}",
		];
		Shading::on_small_stack(|| {
			let mut random = Random(0x9e37_79b9_7f4a_7c15);
			for syntax in Endless::repaired().syntaxes() {
				let Some(ending) = syntax.file_extensions.first() else {
					continue;
				};
				let name = format!("a.{ending}");
				let mut lines = Vec::new();
				for _ in 0..12 {
					let parts = 0..random.next() as usize % 12;
					let parts = parts.map(|_| PARTS[random.next() as usize % PARTS.len()]);
					lines.push(parts.collect::<String>());
					let bytes = 0..random.next() as usize % 12;
					let bytes = bytes.map(|_| (random.next() as usize % 256) as u8);
					let bytes = bytes.filter(|byte| *byte != b'\n').collect::<Vec<_>>();
					lines.push(String::from(String::from_utf8_lossy(&bytes)));
				}
				let Some(shades) = Shading::all(&name, &lines) else {
					continue;
				};
				assert_eq!(shades.len(), lines.len(), "{name} {lines:?}");
				for (line, shades) in lines.iter().zip(shades) {
					let drawn = line.replace('\t', "    ");
					let mut last = 0;
					for (range, _) in shades {
						let piece = drawn.get(range.clone()).unwrap_or_default();
						let is_right = last <= range.start && !piece.is_empty();
						assert!(is_right, "{name} {line:?} {range:?}");
						last = range.end;
					}
				}
			}
		});
	}

	#[test]
	fn next_test_a_comment_across_batches() {
		let mut lines = vec!["let a = 1; /* b"];
		lines.resize(5_000, "if c else d");
		lines.extend(["*/ let e = 2;", "", "let f = 3;"]);
		let shading = Shading::of(Path::new("a.rs"), &lines).expect("a known language");
		let batches = shading.collect::<Vec<_>>();
		assert!(batches.len() > 2);
		// the first screen is there soon only when a batch is small
		assert!(batches.iter().all(|batch| batch.len() < 2_000));
		let shades = batches.concat();
		assert_eq!(shades.len(), lines.len());
		for line in &shades[1..5_000] {
			assert_eq!(*line, [(0..11, Shade::Comment)]);
		}
		assert_eq!(shades[5_000][..2], [(0..2, Shade::Comment), (3..6, Shade::Keyword)]);
		assert_eq!(shades[5_002][0], (0..3, Shade::Keyword));
	}

	#[test]
	fn of_test_one_byte_above_the_limit_of_a_file() {
		// each line counts with the line feed that ends it
		let mut lines = vec!["a".repeat(9_999); 104];
		lines.push("a".repeat(8_575));
		assert_eq!(lines.join("\n").len() + 1, 1024 * 1024);
		assert!(Shading::of(Path::new("a.rs"), &lines).is_some());
		lines[0].push('a');
		assert!(Shading::of(Path::new("a.rs"), &lines).is_none());
	}

	#[test]
	fn next_test_a_line_too_long_to_draw() {
		let shaded = format!("/*{}", "a".repeat(9_998));
		let skipped = format!("/*{}", "a".repeat(9_999));
		let keyword = vec![(0..2, Shade::Keyword)];
		// the comment that begins in the skipped line is not seen, so the next one is code
		let shades = Shading::all("a.rs", &[&*skipped, "if"]);
		assert_eq!(shades, Some(vec![Vec::new(), keyword]));
		let comment = vec![(0..10_000, Shade::Comment)];
		let shades = Shading::all("a.rs", &[&*shaded, "if"]);
		assert_eq!(shades, Some(vec![comment, vec![(0..2, Shade::Comment)]]));
	}

	#[test]
	fn shades_test_a_line_with_thousands_of_pieces() {
		let line = "1,".repeat(5_000);
		let shades = Shading::all("a.rs", &[&*line, "if"]).unwrap_or_default();
		assert_eq!(shades[0].len(), 300);
		assert_eq!(shades[0][299], (598..599, Shade::Number));
		assert_eq!(shades[1], [(0..2, Shade::Keyword)]);
	}

	#[test]
	fn next_test_a_line_made_to_be_slow() {
		// a tenth of a second or more for each line, and a file can have a thousand of them
		let lines = vec!["a".repeat(1_000); 100];
		let mut shading = Shading::of(Path::new("a.js"), &lines).expect("a known language");
		// the first slow batch is forgiven and the second one is the last
		shading.patience = Duration::ZERO;
		assert_eq!(shading.map(|batch| batch.len()).collect::<Vec<_>>(), [1, 1]);
	}

	#[test]
	fn next_test_lines_that_are_slow_only_together() {
		let mut script = vec![format!("cat <<{}", "A".repeat(9_000))];
		script.resize(4_000, String::from("x"));
		let mut nested = vec![String::from("a = [")];
		nested.resize(1_600, "[".repeat(80));
		for (name, lines) in [
			// no line takes long, but there are many in a step
			("a.js", vec!["a".repeat(1_000); 17]),
			// the end mark is made into a rule again for each line
			("a.sh", script),
			// nothing ends the nesting, and each bracket looks at all that are open
			("a.toml", nested),
		] {
			let seconds = Shading::seconds(name, &lines);
			assert!(seconds.iter().all(|seconds| *seconds < 2.), "{name} {seconds:?}");
		}
	}

	#[test]
	fn next_test_one_short_line_that_takes_seconds() {
		for (name, line) in [("a.sv", "a(".repeat(700)), ("a.tf", "a-".repeat(4_990))] {
			let seconds = Shading::seconds(name, &[line]);
			assert!(seconds.iter().all(|seconds| *seconds < 2.), "{name} {seconds:?}");
		}
	}
}

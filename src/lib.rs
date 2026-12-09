//! N-API bindings for `nucleo-matcher`.
//!
//! Two execution models:
//!   * sync (`matchIndexed`, `matchItems`, ...) — runs on the JS thread
//!   * async (`matchIndexedAsync`) — takes one libuv pool slot per query and
//!     shards the haystack across its own threads, started for that query, so the
//!     event loop is never blocked
//!
//! The haystack is interned as `Utf32String` once, in `setItems`/the constructor.
//! Nothing but the pattern crosses the boundary per query, and results come back
//! as typed arrays.

#![deny(clippy::all)]

use napi::bindgen_prelude::*;
use napi_derive::napi;
use nucleo_matcher::pattern::{Atom, AtomKind, CaseMatching, Normalization, Pattern};
use nucleo_matcher::{Config, Matcher, Utf32String};
use std::sync::Arc;
use std::thread;
use unicode_segmentation::UnicodeSegmentation;

// ---------------------------------------------------------------------------
// options
// ---------------------------------------------------------------------------

#[napi(object)]
#[derive(Default)]
pub struct MatcherOptions {
	/// Treat `/` and `\` as word boundaries. Equivalent to zadeh's
	/// `usePathScoring`. Default: false.
	pub match_paths: Option<bool>,
	/// Boost matches near the start of the haystack. Recommended for
	/// autocompletion, not for a general fuzzy picker. Default: false.
	pub prefer_prefix: Option<bool>,
	/// `"ignore"` | `"smart"` | `"respect"`. Default: `"ignore"`.
	pub case_matching: Option<String>,
	/// `"smart"` | `"never"`. Default: `"smart"`.
	pub normalization: Option<String>,
}

#[napi(object)]
pub struct MatchOptions {
	/// Cap the result set to the top N by score. Uses `select_nth_unstable`,
	/// so the tail is never sorted and never marshalled. Must be a
	/// non-negative integer.
	pub max_results: Option<f64>,
	/// Threads to shard the haystack across. Async methods only. Defaults to,
	/// and is capped at, `availableParallelism()`. Must be a non-negative
	/// integer. Ignored (and meaningless) for sync methods.
	pub threads: Option<f64>,
	/// Treat the query as one literal needle: no `^`/`$`/`'`/`!` syntax, and
	/// whitespace is part of the needle rather than an atom separator.
	/// Default: false.
	pub literal: Option<bool>,
	/// Requires `literal: true`; passing it without throws.
	/// `"fuzzy"` | `"substring"` | `"prefix"` | `"postfix"` | `"exact"`.
	/// Default: `"fuzzy"`.
	pub kind: Option<String>,
}

#[napi(object)]
pub struct IndexedMatchResult {
	pub indices: Uint32Array,
	pub scores: Uint32Array,
}

impl From<Hits> for IndexedMatchResult {
	fn from(hits: Hits) -> Self {
		IndexedMatchResult {
			indices: Uint32Array::new(hits.iter().map(|h| h.0).collect()),
			scores: Uint32Array::new(hits.iter().map(|h| h.1).collect()),
		}
	}
}

#[napi(object)]
pub struct MatchedItem {
	pub item: String,
	pub score: u32,
	/// Matched character offsets into `item`, ascending, deduplicated. For
	/// highlighting. Indices are UTF-16 positions, so they work directly with JS
	/// string methods such as `item[i]` and `item.slice(i)`.
	pub indices: Vec<u32>,
}

/// nucleo indexes an item by grapheme (`chars::graphemes`); JS indexes strings by
/// UTF-16 unit. ASCII items without `\r\n` are stored byte for byte, so they pass
/// through (mirrors nucleo's private `has_ascii_graphemes`).
/// Relies on nucleo's default `unicode-segmentation` feature: without it nucleo
/// indexes by `char` and these offsets are wrong.
fn to_utf16_indices(item: &str, mut idxs: Vec<u32>) -> Vec<u32> {
	if !item.is_ascii() || item.contains("\r\n") {
		let starts: Vec<u32> = item
			.graphemes(true)
			.scan(0, |pos, g| {
				let start = *pos;
				*pos += g.encode_utf16().count() as u32;
				Some(start)
			})
			.collect();
		for i in &mut idxs {
			*i = starts[*i as usize];
		}
	}
	idxs
}

// ---------------------------------------------------------------------------
// config plumbing
// ---------------------------------------------------------------------------

struct Settings {
	case_matching: CaseMatching,
	normalization: Normalization,
	config: Config,
}

fn parse_case(s: Option<&str>) -> Result<CaseMatching> {
	Ok(match s.unwrap_or("ignore") {
		"ignore" => CaseMatching::Ignore,
		"smart" => CaseMatching::Smart,
		"respect" => CaseMatching::Respect,
		other => {
			return Err(Error::new(
				Status::InvalidArg,
				format!("caseMatching must be \"ignore\" | \"smart\" | \"respect\", got {other:?}"),
			))
		}
	})
}

fn parse_norm(s: Option<&str>) -> Result<Normalization> {
	Ok(match s.unwrap_or("smart") {
		"smart" => Normalization::Smart,
		"never" => Normalization::Never,
		other => {
			return Err(Error::new(
				Status::InvalidArg,
				format!("normalization must be \"smart\" | \"never\", got {other:?}"),
			))
		}
	})
}

impl Settings {
	fn from_options(o: Option<MatcherOptions>) -> Result<Self> {
		let o = o.unwrap_or_default();
		let mut config = Config::DEFAULT;
		if o.match_paths.unwrap_or(false) {
			config = config.match_paths();
		}
		config.prefer_prefix = o.prefer_prefix.unwrap_or(false);
		Ok(Settings {
			case_matching: parse_case(o.case_matching.as_deref())?,
			normalization: parse_norm(o.normalization.as_deref())?,
			config,
		})
	}

	fn prepare(&self, query: &str, options: Option<&MatchOptions>) -> Result<Prepared> {
		Ok(Prepared {
			needle: self.needle(query, options)?,
			max_results: count("maxResults", options.and_then(|o| o.max_results))?,
			threads: count("threads", options.and_then(|o| o.threads))?,
		})
	}

	fn needle(&self, query: &str, options: Option<&MatchOptions>) -> Result<Needle> {
		let kind = options.and_then(|o| o.kind.as_deref());
		Ok(if options.and_then(|o| o.literal).unwrap_or(false) {
			let kind = parse_kind(kind)?;
			// escape_whitespace = false: `\ ` stays a backslash and a space.
			Needle::Lit(Atom::new(
				query,
				self.case_matching,
				self.normalization,
				kind,
				false,
			))
		} else if let Some(kind) = kind {
			return Err(Error::new(
				Status::InvalidArg,
				format!("kind requires literal: true, got kind {kind:?} without it"),
			));
		} else {
			Needle::Pat(Pattern::parse(
				query,
				self.case_matching,
				self.normalization,
			))
		})
	}
}

/// Validate a numeric option. Typed as `u32`, napi would wrap `-1` to
/// 4294967295 and truncate `1.5` to 1 without a word. Values past `u32::MAX`
/// saturate (`as` casts do), which is what a cap means anyway.
fn count(field: &str, value: Option<f64>) -> Result<Option<u32>> {
	value
		.map(|n| {
			// NaN and ±Infinity fail here too: their `fract()` is NaN.
			if n >= 0.0 && n.fract() == 0.0 {
				Ok(n as u32)
			} else {
				Err(Error::new(
					Status::InvalidArg,
					format!("{field} must be a non-negative integer, got {n}"),
				))
			}
		})
		.transpose()
}

/// A query ready to run: the needle plus the validated numeric options.
struct Prepared {
	needle: Needle,
	max_results: Option<u32>,
	threads: Option<u32>,
}

// ---------------------------------------------------------------------------
// the match loop, shared by sync and async paths
// ---------------------------------------------------------------------------

type Hits = Vec<(u32, u32)>;

/// A parsed query. `Pattern` honours fzf syntax (`^`, `$`, `'`, `!`, whitespace
/// as an atom separator). `Atom` is a single literal needle — the whole query,
/// spaces and metacharacters included. zadeh has no query syntax, so the compat
/// layer uses `Atom`.
///
/// Note that string-escaping is *not* a substitute for this: nucleo only treats
/// `^ $ ' !` as special at atom boundaries, so `a\^b` matches a literal
/// backslash, not a caret.
enum Needle {
	Pat(Pattern),
	Lit(Atom),
}

impl Needle {
	fn score(&self, haystack: nucleo_matcher::Utf32Str<'_>, m: &mut Matcher) -> Option<u32> {
		match self {
			Needle::Pat(p) => p.score(haystack, m),
			Needle::Lit(a) => a.score(haystack, m).map(u32::from),
		}
	}

	/// Appends matched char offsets to `out`; returns the score like `score`.
	fn indices(
		&self,
		haystack: nucleo_matcher::Utf32Str<'_>,
		m: &mut Matcher,
		out: &mut Vec<u32>,
	) -> Option<u32> {
		match self {
			Needle::Pat(p) => p.indices(haystack, m, out),
			Needle::Lit(a) => a.indices(haystack, m, out).map(u32::from),
		}
	}
}

fn parse_kind(s: Option<&str>) -> Result<AtomKind> {
	Ok(match s.unwrap_or("fuzzy") {
    "fuzzy" => AtomKind::Fuzzy,
    "substring" => AtomKind::Substring,
    "prefix" => AtomKind::Prefix,
    "postfix" => AtomKind::Postfix,
    "exact" => AtomKind::Exact,
    other => {
      return Err(Error::new(
        Status::InvalidArg,
        format!("kind must be \"fuzzy\" | \"substring\" | \"prefix\" | \"postfix\" | \"exact\", got {other:?}"),
      ))
    }
  })
}

/// Descending score, ties broken by ascending haystack index.
///
/// The tiebreak is not cosmetic: on a large corpus most results tie, and
/// `sort_unstable` alone lets equal-scored rows reorder between calls.
#[inline]
fn cmp_hit(a: &(u32, u32), b: &(u32, u32)) -> std::cmp::Ordering {
	b.1.cmp(&a.1).then(a.0.cmp(&b.0))
}

fn truncate_and_sort(mut hits: Hits, max_results: Option<u32>) -> Hits {
	let k = max_results.map(|k| k as usize).unwrap_or(usize::MAX);
	if k == 0 {
		return Vec::new();
	}
	if k < hits.len() {
		// O(n) average, versus O(n log n) to sort a tail we are about to drop.
		hits.select_nth_unstable_by(k - 1, cmp_hit);
		hits.truncate(k);
	}
	hits.sort_unstable_by(cmp_hit);
	hits
}

fn score_range(items: &[Utf32String], needle: &Needle, matcher: &mut Matcher, base: u32) -> Hits {
	items
		.iter()
		.enumerate()
		.filter_map(|(i, h)| {
			needle
				.score(h.slice(..), matcher)
				.map(|s| (base + i as u32, s))
		})
		.collect()
}

/// Score the haystack and cap at `max_results`, for every multi-result match
/// method (sync via `ranked`, async via `MatchTask`). `threads > 1` shards
/// large haystacks across OS threads.
fn rank(
	items: &[Utf32String],
	needle: &Needle,
	matcher: &mut Matcher,
	threads: usize,
	max_results: Option<u32>,
) -> Hits {
	let hits = if threads <= 1 || items.len() < 4096 {
		score_range(items, needle, matcher, 0)
	} else {
		score_sharded(items, needle, &matcher.config, threads)
	};
	truncate_and_sort(hits, max_results)
}

fn score_sharded(items: &[Utf32String], needle: &Needle, cfg: &Config, threads: usize) -> Hits {
	let chunk = items.len().div_ceil(threads);
	thread::scope(|s| {
		let handles: Vec<_> = items
			.chunks(chunk)
			.enumerate()
			.map(|(c, slice)| {
				s.spawn(move || {
					// Matcher owns ~a few hundred KB of scratch; one per shard, not one
					// per item. Allocation is amortised across `slice.len()` scores.
					let mut m = Matcher::new(cfg.clone());
					score_range(slice, needle, &mut m, (c * chunk) as u32)
				})
			})
			.collect();
		handles
			.into_iter()
			.flat_map(|h| h.join().unwrap())
			.collect()
	})
}

// ---------------------------------------------------------------------------
// async task
// ---------------------------------------------------------------------------

pub struct MatchTask {
	items: Arc<Vec<Utf32String>>,
	needle: Needle,
	config: Config,
	max_results: Option<u32>,
	threads: usize,
}

impl Task for MatchTask {
	type Output = Hits;
	type JsValue = IndexedMatchResult;

	fn compute(&mut self) -> Result<Self::Output> {
		let mut m = Matcher::new(self.config.clone());
		Ok(rank(
			&self.items,
			&self.needle,
			&mut m,
			self.threads,
			self.max_results,
		))
	}

	fn resolve(&mut self, _env: Env, hits: Self::Output) -> Result<Self::JsValue> {
		Ok(hits.into())
	}
}

// ---------------------------------------------------------------------------
// public class
// ---------------------------------------------------------------------------

#[napi]
pub struct NucleoMatcher {
	raw: Arc<Vec<String>>,
	items: Arc<Vec<Utf32String>>,
	matcher: Matcher,
	settings: Settings,
	default_threads: usize,
}

impl NucleoMatcher {
	/// Sync path: build the needle, then rank on the JS thread with the reused matcher.
	fn ranked(&mut self, query: &str, options: Option<&MatchOptions>) -> Result<(Needle, Hits)> {
		let q = self.settings.prepare(query, options)?;
		let hits = rank(&self.items, &q.needle, &mut self.matcher, 1, q.max_results);
		Ok((q.needle, hits))
	}
}

#[napi]
impl NucleoMatcher {
	#[napi(constructor)]
	pub fn new(items: Vec<String>, options: Option<MatcherOptions>) -> Result<Self> {
		let settings = Settings::from_options(options)?;
		let interned: Vec<Utf32String> = items.iter().map(|s| s.as_str().into()).collect();
		Ok(Self {
			raw: Arc::new(items),
			items: Arc::new(interned),
			matcher: Matcher::new(settings.config.clone()),
			settings,
			default_threads: thread::available_parallelism().map_or(4, |n| n.get()),
		})
	}

	/// Replace the haystack. Re-interns; O(total bytes).
	#[napi]
	pub fn set_items(&mut self, items: Vec<String>) {
		self.items = Arc::new(items.iter().map(|s| s.as_str().into()).collect());
		self.raw = Arc::new(items);
	}

	#[napi(getter)]
	pub fn size(&self) -> u32 {
		self.raw.len() as u32
	}

	/// Look up an item by haystack index. Cheaper than shipping the whole
	/// corpus back and forth.
	#[napi]
	pub fn item_at(&self, index: u32) -> Option<String> {
		self.raw.get(index as usize).cloned()
	}

	/// Synchronous match. Returns parallel typed arrays of haystack indices and
	/// scores, sorted by descending score. No strings cross the boundary.
	#[napi]
	pub fn match_indexed(
		&mut self,
		query: String,
		options: Option<MatchOptions>,
	) -> Result<IndexedMatchResult> {
		Ok(self.ranked(&query, options.as_ref())?.1.into())
	}

	/// Asynchronous match. Takes one slot in libuv's pool and shards the
	/// haystack across its own threads, started for this query. The JS thread
	/// is free for the duration.
	///
	/// libuv's pool defaults to 4 threads, which limits only how many async
	/// queries run at once. Raise `UV_THREADPOOL_SIZE` before requiring this
	/// module only if you run more than 4 concurrently.
	///
	/// Indices refer to the haystack as it was at call time. If `setItems` runs
	/// before the promise resolves, `itemAt` reads the new list: drop the result.
	#[napi(ts_return_type = "Promise<IndexedMatchResult>")]
	pub fn match_indexed_async(
		&self,
		query: String,
		options: Option<MatchOptions>,
	) -> Result<AsyncTask<MatchTask>> {
		let q = self.settings.prepare(&query, options.as_ref())?;
		// More threads than cores only adds spawn cost, and each one is a chance
		// for the OS to refuse and abort the process (`panic = "abort"`).
		let threads = q
			.threads
			.map_or(self.default_threads, |t| t as usize)
			.clamp(1, self.default_threads);
		Ok(AsyncTask::new(MatchTask {
			items: Arc::clone(&self.items),
			needle: q.needle,
			config: self.settings.config.clone(),
			max_results: q.max_results,
			threads,
		}))
	}

	/// Match and return the matched strings, their scores, and the character
	/// offsets that matched — for highlighting. Costs a second pass over the
	/// survivors, so prefer `matchIndexed` when you do not need offsets.
	#[napi]
	pub fn match_items(
		&mut self,
		query: String,
		options: Option<MatchOptions>,
	) -> Result<Vec<MatchedItem>> {
		let (needle, hits) = self.ranked(&query, options.as_ref())?;
		Ok(hits
			.into_iter()
			.map(|(i, score)| {
				let mut indices = Vec::new();
				needle.indices(
					self.items[i as usize].slice(..),
					&mut self.matcher,
					&mut indices,
				);
				indices.sort_unstable();
				indices.dedup();
				let item = &self.raw[i as usize];
				MatchedItem {
					indices: to_utf16_indices(item, indices),
					item: item.clone(),
					score,
				}
			})
			.collect())
	}

	/// Score one haystack against one query. `undefined` when there is no match.
	///
	/// This is the one entry point where N-API is measurably slower than a
	/// wasm-bindgen equivalent (~290ns vs ~150ns per call), because every string
	/// argument costs a two-pass `napi_get_value_string_utf8`. Batch through
	/// `matchIndexed` in hot paths.
	#[napi]
	pub fn score(
		&mut self,
		query: String,
		haystack: String,
		options: Option<MatchOptions>,
	) -> Result<Option<u32>> {
		let needle = self.settings.prepare(&query, options.as_ref())?.needle;
		let hs: Utf32String = haystack.as_str().into();
		Ok(needle.score(hs.slice(..), &mut self.matcher))
	}
}

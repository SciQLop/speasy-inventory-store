//! SciQLop's product search, over the store's leaves:
//! - query syntax: SciQLopPlots QueryParser.cpp (free text, `field:value`, quoted tokens);
//! - filters: ProductsFlatFilterModel::filters_match (after/before on stop/start_date, provider, any metadata key);
//! - fuzzy signal: SubsequenceMatcher.hpp, same scores;
//! - BM25F signal: SciQLop components/smart_search/bm25_index.py, same tokens and constants.
//!
//! The text of a leaf follows SciQLop's speasy plugin: path = display names from the provider down, joined by ' ';
//! meta = name, then " key: value" for each scalar metadata, sorted by key (a QMap), then the plugin's extra keys.
use crate::store::{Meta, Store, Val};
use hashbrown::{DefaultHashBuilder, HashMap};
use std::hash::BuildHasher;
use rayon::prelude::*;
use std::cell::RefCell;

/// Where a store's nodes sit in the whole inventory: their search texts include what is above the store's root.
#[derive(Clone, Default)]
pub struct Place {
    /// display names above the store's root, from the top of the inventory down
    pub above: Vec<String>,
    /// descriptions inherited from those ancestors
    pub above_desc: Vec<String>,
    /// the store root's display name; None: the root isn't shown (a standalone store, whose root is "all")
    pub root_name: Option<String>,
}

/// Leaf texts are not kept (they would be ~150 MB): each search regenerates them, which costs less than scoring them.
/// Postings are one flat array (CSR by term), sized exactly: building leaves no garbage behind.
pub struct SearchIndex {
    pub leaves: Vec<u32>,
    pub place: Place,
    hasher: DefaultHashBuilder,
    // simplify: a term is its 64-bit hash, no string kept; two terms colliding (~1e-8 for 300k terms) would share
    // postings. Keep the strings (or check them on lookup) if that ever matters.
    terms: HashMap<u64, u32>,
    post_start: Vec<u32>,
    postings: Vec<(u32, u16, u16)>, // (leaf, tf in path, tf in meta), grouped by term
    path_len: Vec<u32>,
    meta_len: Vec<u32>,
    path_total: f64,
    meta_total: f64,
}

// ---------- leaf texts ----------

pub fn display_name(st: &Store, row: u32) -> String {
    match st.get(row, "name") {
        Some(Meta::Str(n)) if n != "AMDA" => n.to_owned(),
        _ => st.key(row).to_owned(),
    }
}

/// QVariant::toString of what get_node_meta keeps: scalars only (lists render as "" in a QVariantList).
fn scalar_text(st: &Store, m: &Meta) -> Option<String> {
    match m {
        Meta::Str(s) => Some((*s).to_owned()),
        Meta::Other(Val::Int(i)) => Some(i.to_string()),
        Meta::Other(Val::Float(f)) => Some(f.to_string()),
        Meta::Other(Val::Bool(b)) => Some((if *b { "true" } else { "false" }).to_owned()),
        Meta::Other(Val::Str(id)) => Some(st.s.str(*id).to_owned()),
        _ => None,
    }
}

/// Ancestors of `row` inside its store, top first; the store root only when the place shows it.
fn ancestors(st: &Store, row: u32, place: &Place) -> Vec<u32> {
    let mut chain: Vec<u32> = std::iter::successors(st.parent(row), |&p| st.parent(p)).collect();
    if place.root_name.is_none() {
        chain.pop();
    }
    chain.reverse();
    chain
}

pub fn node_desc(st: &Store, row: u32) -> Option<String> {
    match st.get(row, "desc").or_else(|| st.get(row, "description")) {
        Some(Meta::Str(d)) if !d.is_empty() => Some(d.to_owned()),
        _ => None,
    }
}

pub fn leaf_texts(st: &Store, row: u32, place: &Place) -> (String, String) {
    let chain = ancestors(st, row, place);
    let shown = |a: u32| match (&place.root_name, a) {
        (Some(root), 0) => root.clone(),
        _ => display_name(st, a),
    };
    let name = shown(row);
    let path = place.above.iter().cloned().chain(chain.iter().map(|&a| shown(a))).chain([name.clone()])
        .collect::<Vec<_>>().join(" ");
    let description = place.above_desc.iter().cloned().chain(chain.iter().filter_map(|&a| node_desc(st, a)))
        .collect::<Vec<_>>().join(" ");
    let speasy_id = format!("{}/{}", st.provider(row), st.uid(row));
    let mut fields: Vec<(String, String)> = st
        .meta(row)
        .filter(|(k, _)| !k.starts_with('_'))
        .filter_map(|(k, v)| scalar_text(st, &v).map(|t| (k.to_owned(), t)))
        .collect();
    fields.push(("provider".into(), st.provider(row).into()));
    if !st.uid(row).is_empty() {
        // without a uid it is no provider's product: only its metadata says what it is
        fields.extend([
            ("uid".into(), st.uid(row).into()),
            ("speasy_id".into(), speasy_id.clone()),
            ("stable_id".into(), speasy_id),
        ]);
    }
    if !description.is_empty() {
        fields.push(("instrument_description".into(), description));
    }
    fields.sort_by(|a, b| a.0.cmp(&b.0));
    fields.dedup_by(|a, b| a.0 == b.0);
    let meta = fields.iter().fold(name, |acc, (k, v)| acc + " " + k + ": " + v);
    (path, meta)
}

// ---------- BM25F ----------

const K1: f64 = 1.5;
const B: f64 = 0.75;
const W_PATH: f64 = 6.0;
const W_META: f64 = 1.0;

/// Python's `re.findall(r'[a-z0-9]+', text.lower())`.
fn tokens(text: &str) -> impl Iterator<Item = String> + '_ {
    let lowered = text.chars().map(|c| c.to_lowercase().next().unwrap_or(c));
    let mut current = String::new();
    let mut out = Vec::new();
    for c in lowered.chain([' ']) {
        if c.is_ascii_lowercase() || c.is_ascii_digit() {
            current.push(c);
        } else if !current.is_empty() {
            out.push(std::mem::take(&mut current));
        }
    }
    out.into_iter()
}

/// Same tokens as `tokens`, as slices of one lowered buffer: no allocation per token.
fn for_each_token(text: &str, mut f: impl FnMut(&str)) {
    let lowered: String = text.chars().map(|c| c.to_lowercase().next().unwrap_or(c)).collect();
    let bytes = lowered.as_bytes();
    let mut start = None;
    for (i, b) in bytes.iter().chain([&b' ']).enumerate() {
        match (b.is_ascii_lowercase() || b.is_ascii_digit(), start) {
            (true, None) => start = Some(i),
            (false, Some(s)) => {
                f(&lowered[s..i]);
                start = None;
            }
            _ => {}
        }
    }
}

const BUILD_CHUNK: usize = 8192;

/// One leaf's terms: (term hash, tf in path, tf in meta).
fn leaf_terms(st: &Store, row: u32, place: &Place, hasher: &DefaultHashBuilder) -> Vec<(u64, u16, u16)> {
    let (path, meta) = leaf_texts(st, row, place);
    let mut tf: HashMap<u64, (u16, u16)> = HashMap::new();
    for_each_token(&path, |t| tf.entry(hasher.hash_one(t)).or_default().0 += 1);
    for_each_token(&meta, |t| {
        let e = tf.entry(hasher.hash_one(t)).or_default();
        e.1 = e.1.saturating_add(1);
    });
    tf.into_iter().map(|(h, (p, m))| (h, p, m)).collect()
}

impl SearchIndex {
    pub fn build(st: &Store, leaf_kinds: &[&str], place: Place) -> SearchIndex {
        let leaves: Vec<u32> = (0..st.len() as u32).filter(|&r| st.is_live(r) && leaf_kinds.contains(&st.kind(r))).collect();
        let hasher = DefaultHashBuilder::default();
        let mut terms: HashMap<u64, u32> = HashMap::with_capacity(leaves.len() * 4);
        let mut df: Vec<u32> = Vec::with_capacity(leaves.len() * 4);
        let mut fwd = Vec::<(u32, u16, u16)>::with_capacity(leaves.len() * 100); // ~100 distinct terms per leaf
        let mut fwd_start = Vec::with_capacity(leaves.len() + 1);
        fwd_start.push(0u32);
        let (mut path_len, mut meta_len) = (Vec::with_capacity(leaves.len()), Vec::with_capacity(leaves.len()));
        // texts are tokenized in parallel, a bounded chunk at a time; term ids are given in leaf order
        for chunk in leaves.chunks(BUILD_CHUNK) {
            let docs: Vec<Vec<(u64, u16, u16)>> =
                chunk.par_iter().map(|&row| leaf_terms(st, row, &place, &hasher)).collect();
            for doc in docs {
                let (mut np, mut nm) = (0u32, 0u32);
                for (h, p, m) in doc {
                    let id = *terms.entry(h).or_insert_with(|| {
                        df.push(0);
                        (df.len() - 1) as u32
                    });
                    df[id as usize] += 1;
                    fwd.push((id, p, m));
                    (np, nm) = (np + p as u32, nm + m as u32);
                }
                fwd_start.push(fwd.len() as u32);
                path_len.push(np);
                meta_len.push(nm);
            }
        }
        let mut post_start = Vec::with_capacity(df.len() + 1);
        post_start.push(0u32);
        for &d in &df {
            post_start.push(post_start.last().unwrap() + d);
        }
        let mut next = post_start.clone();
        let mut postings = vec![(0u32, 0u16, 0u16); fwd.len()];
        for doc in 0..leaves.len() {
            for &(id, p, m) in &fwd[fwd_start[doc] as usize..fwd_start[doc + 1] as usize] {
                postings[next[id as usize] as usize] = (doc as u32, p, m);
                next[id as usize] += 1;
            }
        }
        let total = |v: &[u32]| v.iter().map(|&x| x as f64).sum::<f64>();
        let (path_total, meta_total) = (total(&path_len), total(&meta_len));
        SearchIndex { leaves, place, hasher, terms, post_start, postings, path_len, meta_len, path_total, meta_total }
    }

    fn posting(&self, term: &str) -> Option<&[(u32, u16, u16)]> {
        let id = *self.terms.get(&self.hasher.hash_one(term))? as usize;
        Some(&self.postings[self.post_start[id] as usize..self.post_start[id + 1] as usize])
    }

    /// (leaf index, raw BM25F score) for every leaf matching at least one term.
    pub fn bm25(&self, query: &str) -> Vec<(usize, f64)> {
        bm25_multi(&[self], query).into_iter().map(|(_, leaf, score)| (leaf, score)).collect()
    }

    /// (leaf index, fuzzy score) of the leaves passing the filters with a non-zero score, like the flat filter model.
    pub fn fuzzy(&self, st: &Store, query: &Query) -> Vec<(usize, i32)> {
        let lowered: Vec<Vec<char>> = query.free_text.iter().map(|t| lower(t)).collect();
        self.leaves
            .par_iter()
            .enumerate()
            .filter(|(_, row)| filters_match(st, **row, &query.filters))
            .map(|(i, &row)| {
                if lowered.is_empty() {
                    return (i, 1);
                }
                let (path, meta) = leaf_texts(st, row, &self.place);
                (i, free_text_score(&lowered, &path, &meta))
            })
            .filter(|&(_, s)| s > 0)
            .collect()
    }

    pub fn heap_bytes(&self) -> usize {
        self.leaves.capacity() * 4
            + self.terms.capacity() * 13
            + self.post_start.capacity() * 4
            + self.postings.capacity() * 8
            + (self.path_len.capacity() + self.meta_len.capacity()) * 4
    }
}

/// BM25F over several indexes as if they were one corpus: document count, average lengths and term document
/// frequencies are summed across them, so scores equal one index built over everything (SciQLop's single index).
/// Returns (index position, leaf index, raw score).
pub fn bm25_multi(indexes: &[&SearchIndex], query: &str) -> Vec<(usize, usize, f64)> {
    let n_docs: f64 = indexes.iter().map(|i| i.leaves.len() as f64).sum();
    if n_docs == 0.0 {
        return Vec::new();
    }
    let path_avgdl = indexes.iter().map(|i| i.path_total).sum::<f64>() / n_docs;
    let meta_avgdl = indexes.iter().map(|i| i.meta_total).sum::<f64>() / n_docs;
    let avgdl = W_PATH * path_avgdl + W_META * meta_avgdl;
    let mut scores: Vec<Vec<f64>> = indexes.iter().map(|i| vec![0.0; i.leaves.len()]).collect();
    let mut hits: Vec<Vec<bool>> = indexes.iter().map(|i| vec![false; i.leaves.len()]).collect();
    for term in tokens(query) {
        let postings: Vec<Option<&[(u32, u16, u16)]>> = indexes.iter().map(|i| i.posting(&term)).collect();
        let n = postings.iter().flatten().map(|p| p.len() as f64).sum::<f64>();
        if n == 0.0 {
            continue;
        }
        let idf = ((n_docs - n + 0.5) / (n + 0.5) + 1.0).ln();
        for (x, posting) in postings.iter().enumerate() {
            let index = indexes[x];
            for &(doc, p, m) in posting.iter().flat_map(|p| p.iter()) {
                let d = doc as usize;
                let tf = W_PATH * p as f64 + W_META * m as f64;
                let doc_len = W_PATH * index.path_len[d] as f64 + W_META * index.meta_len[d] as f64;
                scores[x][d] += idf * (tf * (K1 + 1.0)) / (tf + K1 * (1.0 - B + B * doc_len / avgdl));
                hits[x][d] = true;
            }
        }
    }
    (0..indexes.len())
        .flat_map(|x| {
            let (s, h) = (&scores[x], &hits[x]);
            (0..s.len()).filter(move |&d| h[d]).map(move |d| (x, d, s[d]))
        })
        .collect()
}

// ---------- fuzzy subsequence matcher (SubsequenceMatcher.hpp) ----------

const NEG_INF: i32 = i32::MIN / 2;

fn lower(s: &str) -> Vec<char> {
    s.chars().map(|c| c.to_lowercase().next().unwrap_or(c)).collect()
}

fn word_start_bonus(prev: Option<char>, c: char) -> i32 {
    match prev {
        None | Some('_' | ' ' | '/') => 3,
        Some(p) if c.is_uppercase() && p.is_lowercase() => 2,
        _ => 0,
    }
}

/// A candidate lowercased with its word-start bonuses: computed once per text, shared by every query token.
#[derive(Default)]
struct Prepared {
    lower: Vec<char>,
    bonus: Vec<i32>,
}

impl Prepared {
    fn fill(&mut self, candidate: &str) {
        self.lower.clear();
        self.bonus.clear();
        let mut prev_char = None;
        for c in candidate.chars() {
            self.lower.push(c.to_lowercase().next().unwrap_or(c));
            self.bonus.push(word_start_bonus(prev_char, c));
            prev_char = Some(c);
        }
    }
}

#[derive(Default)]
struct Scratch {
    path: Prepared,
    meta: Prepared,
    prev: Vec<i32>,
    cur: Vec<i32>,
}

thread_local! { static SCRATCH: RefCell<Scratch> = RefCell::new(Scratch::default()); }

/// Best alignment of `query` (already lowercased) as a subsequence of the candidate; -1 when there is none.
fn best_alignment(query: &[char], c: &Prepared, prev: &mut Vec<i32>, cur: &mut Vec<i32>) -> i32 {
    let (n, m) = (c.lower.len(), query.len());
    if m > n {
        return -1;
    }
    prev.clear();
    prev.extend((0..n).map(|i| if c.lower[i] == query[0] { 1 + c.bonus[i] } else { NEG_INF }));
    for &qj in &query[1..] {
        cur.clear();
        cur.resize(n, NEG_INF);
        let mut prefix_max = NEG_INF;
        for i in 0..n {
            let adjacent = if i >= 1 && prev[i - 1] != NEG_INF { prev[i - 1] + 4 } else { NEG_INF };
            let best_prev = prefix_max.max(adjacent);
            if best_prev != NEG_INF && qj == c.lower[i] {
                cur[i] = best_prev + 1 + c.bonus[i];
            }
            if i >= 1 && prev[i - 1] > prefix_max {
                prefix_max = prev[i - 1];
            }
        }
        std::mem::swap(prev, cur);
    }
    let best = prev.iter().copied().max().unwrap_or(NEG_INF);
    if best == NEG_INF { -1 } else { best }
}

fn score_prepared(query: &[char], c: &Prepared, prev: &mut Vec<i32>, cur: &mut Vec<i32>) -> i32 {
    if query.is_empty() {
        return 1;
    }
    if c.lower.is_empty() {
        return 0;
    }
    let raw = best_alignment(query, c, prev, cur);
    if raw < 0 {
        return 0;
    }
    let length_penalty = c.lower.len() as i32 - query.len() as i32;
    1.max(raw * 100 / (100 + length_penalty))
}

pub fn subsequence_score(query: &[char], candidate: &str) -> i32 {
    SCRATCH.with(|s| {
        let s = &mut *s.borrow_mut();
        s.path.fill(candidate);
        score_prepared(query, &s.path, &mut s.prev, &mut s.cur)
    })
}

/// ProductsFlatFilterModel::free_text_score: every token must match path or meta; scores add up.
fn free_text_score(tokens: &[Vec<char>], path: &str, meta: &str) -> i32 {
    if tokens.is_empty() {
        return 1;
    }
    SCRATCH.with(|s| {
        let s = &mut *s.borrow_mut();
        s.path.fill(path);
        s.meta.fill(meta);
        let mut total = 0;
        for t in tokens {
            let score = score_prepared(t, &s.path, &mut s.prev, &mut s.cur)
                .max(score_prepared(t, &s.meta, &mut s.prev, &mut s.cur));
            if score == 0 {
                return 0;
            }
            total += score;
        }
        total
    })
}

// ---------- query syntax (QueryParser.cpp) and filters ----------

pub struct Filter {
    pub field: String,
    pub value: String,
    date: Option<Instant>,
}

#[derive(Default)]
pub struct Query {
    pub free_text: Vec<String>,
    pub filters: Vec<Filter>,
}

fn extract_token(chars: &[char], pos: &mut usize) -> String {
    if *pos < chars.len() && chars[*pos] == '"' {
        *pos += 1;
        let start = *pos;
        while *pos < chars.len() && chars[*pos] != '"' {
            *pos += 1;
        }
        let token = chars[start..*pos].iter().collect();
        if *pos < chars.len() {
            *pos += 1;
        }
        return token;
    }
    let start = *pos;
    while *pos < chars.len() && !chars[*pos].is_whitespace() {
        *pos += 1;
    }
    chars[start..*pos].iter().collect()
}

pub fn parse(input: &str) -> Query {
    let chars: Vec<char> = input.chars().collect();
    let (mut q, mut pos) = (Query::default(), 0);
    while pos < chars.len() {
        while pos < chars.len() && chars[pos].is_whitespace() {
            pos += 1;
        }
        if pos >= chars.len() {
            break;
        }
        let colon = (chars[pos] != '"')
            .then(|| chars[pos..].iter().take_while(|c| !c.is_whitespace()).position(|&c| c == ':'))
            .flatten();
        match colon {
            Some(offset) => {
                let field: String = chars[pos..pos + offset].iter().collect();
                pos += offset + 1;
                let value = extract_token(&chars, &mut pos);
                let date = match field.to_lowercase().as_str() {
                    "after" => partial_date(&value, false),
                    "before" => partial_date(&value, true),
                    _ => None,
                };
                q.filters.push(Filter { field, value, date });
            }
            None => {
                let text = extract_token(&chars, &mut pos);
                if !text.is_empty() {
                    q.free_text.push(text);
                }
            }
        }
    }
    q
}

/// An instant: milliseconds since 1970-01-01 UTC.
type Instant = i64;

/// "YYYY-MM-DD[(T| )HH:MM[:SS[.fff]]][Z|±HH:MM|±HHMM]" as an instant. No offset means UTC: speasy's dates are UTC,
/// and SciQLopPlots builds its short query dates ("2020", "2020-03") in UTC too.
fn iso(s: &str) -> Option<Instant> {
    let b = s.as_bytes();
    let num = |a: usize, e: usize| -> Option<i64> {
        s.get(a..e).filter(|x| !x.is_empty() && x.bytes().all(|c| c.is_ascii_digit()))?.parse().ok()
    };
    if b.get(4) != Some(&b'-') || b.get(7) != Some(&b'-') {
        return None;
    }
    let (y, m, d) = (num(0, 4)?, num(5, 7)?, num(8, 10)?);
    let (mut h, mut mi, mut sec, mut ms, mut rest) = (0, 0, 0, 0, 10);
    if matches!(b.get(10), Some(b'T') | Some(b' ')) {
        (h, mi, rest) = (num(11, 13)?, num(14, 16)?, 16);
        if b.get(16) == Some(&b':') {
            (sec, rest) = (num(17, 19)?, 19);
            if b.get(19) == Some(&b'.') {
                let digits = s[20..].bytes().take_while(u8::is_ascii_digit).count();
                let frac = &s[20..20 + digits];
                ms = format!("{frac:0<3}").get(..3)?.parse().ok()?;
                rest = 20 + digits;
            }
        }
    }
    let offset_min = utc_offset_minutes(&s[rest..])?;
    let seconds = days_from_civil(y, m, d) * 86400 + h * 3600 + mi * 60 + sec - offset_min * 60;
    Some(seconds * 1000 + ms)
}

fn utc_offset_minutes(tail: &str) -> Option<i64> {
    let sign = match tail.as_bytes().first() {
        None => return Some(0),
        Some(b'Z') | Some(b'z') if tail.len() == 1 => return Some(0),
        Some(b'+') => 1,
        Some(b'-') => -1,
        _ => return None,
    };
    let digits: String = tail[1..].chars().filter(|c| *c != ':').collect();
    if digits.len() != 4 || !digits.bytes().all(|c| c.is_ascii_digit()) {
        return None;
    }
    Some(sign * (digits[..2].parse::<i64>().ok()? * 60 + digits[2..].parse::<i64>().ok()?))
}

/// Days since 1970-01-01 of a proleptic Gregorian date: http://howardhinnant.github.io/date_algorithms.html
fn days_from_civil(y: i64, m: i64, d: i64) -> i64 {
    let y = if m <= 2 { y - 1 } else { y };
    let era = y.div_euclid(400);
    let yoe = y - era * 400;
    let doy = (153 * (if m > 2 { m - 3 } else { m + 9 }) + 2) / 5 + d - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    era * 146097 + doe - 719468
}

fn at(y: i64, m: i64, d: i64, end: bool) -> Instant {
    days_from_civil(y, m, d) * 86_400_000 + if end { 86_399_000 } else { 0 }
}

fn days_in_month(y: u32, m: u32) -> u32 {
    match m {
        2 if (y % 4 == 0 && y % 100 != 0) || y % 400 == 0 => 29,
        2 => 28,
        4 | 6 | 9 | 11 => 30,
        _ => 31,
    }
}

/// QueryParser's parse_partial_date: "2020", "2020-3", "2020-03-15" (start or end of the period) or an ISO datetime.
fn partial_date(v: &str, end: bool) -> Option<Instant> {
    let parts: Vec<&str> = v.split('-').collect();
    let digits = |s: &str| !s.is_empty() && s.bytes().all(|c| c.is_ascii_digit());
    match parts.as_slice() {
        [y] if y.len() == 4 && digits(y) => {
            let y = y.parse().ok()?;
            Some(if end { at(y, 12, 31, true) } else { at(y, 1, 1, false) })
        }
        [y, m] if y.len() == 4 && digits(y) && (1..=2).contains(&m.len()) && digits(m) => {
            let (y, m): (i64, i64) = (y.parse().ok()?, m.parse().ok()?);
            Some(at(y, m, if end { days_in_month(y as u32, m as u32) as i64 } else { 1 }, end))
        }
        _ if v.len() == 10 => iso(v).map(|t| t + if end { 86_399_000 } else { 0 }),
        _ => iso(v),
    }
}

fn meta_string(st: &Store, row: u32, key: &str) -> Option<String> {
    st.get(row, key).and_then(|m| scalar_text(st, &m))
}

fn filters_match(st: &Store, row: u32, filters: &[Filter]) -> bool {
    filters.iter().all(|f| match f.field.to_lowercase().as_str() {
        "after" => f.date.is_some_and(|d| meta_string(st, row, "stop_date").and_then(|s| iso(&s)).is_some_and(|n| n >= d)),
        "before" => {
            f.date.is_some_and(|d| meta_string(st, row, "start_date").and_then(|s| iso(&s)).is_some_and(|n| n <= d))
        }
        // simplify: `type:` needs SciQLop's ParameterType (data_serie_type); add it as a column at ingest
        "provider" => st.provider(row).eq_ignore_ascii_case(&f.value),
        _ => meta_string(st, row, &f.field).is_some_and(|v| v.to_lowercase() == f.value.to_lowercase()),
    })
}

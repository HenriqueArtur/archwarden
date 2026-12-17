//! The import graph, for the questions a single file cannot answer.
//!
//! Every rule before this one was lexical, or asked about one file's own
//! imports. *"Does this end up depending on that?"* and *"is there a loop
//! here?"* are the first that need the whole shape, and `resolve.rs` says why
//! there was no index until now: one with no reader would be code nobody could
//! test. There are two readers now — issues #70 and #71 — and they are the
//! same traversal asked twice, which is why the graph is built once and both
//! are asked of it.
//!
//! # What it costs, and when
//!
//! Built from facts the run already has: every `ImportFact` carries where it
//! resolved. No file is read for it and nothing is resolved twice.
//!
//! It is built from [`FileEdges`] rather than from `FileFacts`, and that is
//! the point of the type: the run has to hold every file's edges at once,
//! because the graph needs all of them before any query can run, and holding
//! every file's *facts* to answer "who imports whom" would keep every export,
//! every call and every name in memory for data nothing reads.
//!
//! A loop query is not the per-file walk it looks like. The strongly
//! connected components are worked out once, O(edges), and a file outside
//! every one answers at once; see [`ImportGraph::cycle_through`].
//!
//! It is still O(edges) to build and O(edges) per query, so it is built only
//! when a rule asks — `RuleEngine::needs_graph`, gated the way `reads_files`
//! already gates the cache. dependency-cruiser's performance complaints are
//! this shape of whole-graph traversal, and a repository with no cycle rule
//! should not pay for one.

use std::collections::{HashMap, HashSet};
use std::sync::{Arc, Mutex, OnceLock};

use crate::{facts::FileFacts, path::RepoRelPath};

/// One import that landed on a file in this repository.
///
/// `type_only` rides on the edge rather than being decided when the graph is
/// built, because the two rules that read the graph each carry their own
/// `include_type_only` and may disagree. Baking the flag in would mean one
/// graph per rule, and a graph costs a resolution pass over the repository.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Edge {
    /// Where the import landed.
    pub to: RepoRelPath,
    /// Whether it was written as `import type`, or marked `type` inline.
    pub type_only: bool,
}

/// What one file imports, reduced to what the graph needs.
///
/// The narrow shape is deliberate. See the note on memory at the top of this
/// module: this is what a run keeps for every file at once, so it holds paths
/// and a flag and nothing else.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FileEdges {
    /// The importing file.
    pub from: RepoRelPath,
    /// Every in-repo import it makes, in source order.
    pub to: Vec<Edge>,
}

impl FileEdges {
    /// Reduces one file's facts to its edges.
    ///
    /// An import that did not resolve is not an edge. A boundary rule cannot
    /// see one either — `Outcomes::unresolved` is where the run says so out
    /// loud — and inventing a destination would have the graph report a chain
    /// through a file nobody wrote.
    #[must_use]
    pub fn of(facts: &FileFacts) -> Self {
        Self {
            from: facts.path.clone(),
            to: facts
                .imports
                .iter()
                .filter_map(|import| {
                    Some(Edge {
                        to: import.resolved.clone()?,
                        type_only: import.type_only,
                    })
                })
                .collect(),
        }
    }
}

/// How far a search will walk before giving up.
///
/// A forty-file cycle is technically correct and useless: nobody reads it and
/// nobody can act on it. The limit is generous enough to catch the loops
/// people actually create and small enough that the answer stays a sentence.
pub const MAX_DEPTH: usize = 12;

/// Every file that can get to one of a named set of targets, shared between
/// the threads that ask.
type Reaching = Arc<HashSet<RepoRelPath>>;

/// Who imports whom, as resolved paths.
#[derive(Debug, Default)]
pub struct ImportGraph {
    /// Forward edges only. The reverse index `resolve.rs` declined to build is
    /// still not here: nothing asks "who imports this?", and an index with no
    /// reader is the thing that note refuses.
    ///
    /// Hashed rather than ordered: nothing walks this map in order, and every
    /// question asks it once per step of a search. An ordered map compares
    /// paths component by component on each of those, which on a large
    /// repository was most of a run.
    edges: HashMap<RepoRelPath, Vec<Edge>>,
    /// Which loop-bearing component each file sits in, counting type
    /// imports. Worked out once, the first time a cycle is asked about. See
    /// [`ImportGraph::cycle_through`].
    with_types: OnceLock<HashMap<RepoRelPath, usize>>,
    /// The same, with type imports left out.
    without_types: OnceLock<HashMap<RepoRelPath, usize>>,
    /// For each named target set and setting of `include_type_only`, every
    /// file that can get to one of the targets. See [`ImportGraph::reaches`].
    reaching: Mutex<HashMap<(String, bool), Reaching>>,
}

impl ImportGraph {
    /// Builds the graph from the edges of every file the run resolved.
    #[must_use]
    pub fn of(files: impl Iterator<Item = FileEdges>) -> Self {
        let mut edges: HashMap<RepoRelPath, Vec<Edge>> = HashMap::new();

        for file in files {
            for edge in file.to {
                // A file importing itself is not a cycle anybody means, and
                // reporting it would be reporting a typo as an architecture
                // fault. Filtered here rather than in `FileEdges::of`, so a
                // caller that builds edges by hand cannot reintroduce it.
                if edge.to == file.from {
                    continue;
                }
                edges.entry(file.from.clone()).or_default().push(edge);
            }
        }

        Self {
            edges,
            with_types: OnceLock::new(),
            without_types: OnceLock::new(),
            reaching: Mutex::new(HashMap::new()),
        }
    }

    /// What `from` imports directly.
    fn out(&self, from: &RepoRelPath) -> &[Edge] {
        self.edges.get(from).map_or(&[], Vec::as_slice)
    }

    /// The shortest loop that comes back to `from`, if there is one.
    ///
    /// Breadth-first, so the answer is the shortest: a two-file loop reported
    /// as itself rather than as whatever nine-file walk happened to be found
    /// first. The shortest is not always the one to fix, and it is always the
    /// one that can be read.
    ///
    /// The chain starts and ends at `from`, so `a -> b -> a` comes back as
    /// three entries. A reader needs both ends to see that it closed.
    ///
    /// `include_type_only` decides whether `import type` is followed. It is
    /// not an edge at runtime — the import is erased — so a loop made only of
    /// type imports cannot deadlock anything. It *is* one at compile time,
    /// which is why the choice is the caller's and matches the flag
    /// `import-boundary` already has.
    #[must_use]
    pub fn cycle_through(
        &self,
        from: &RepoRelPath,
        include_type_only: bool,
    ) -> Option<Vec<RepoRelPath>> {
        // Every loop through a file lies inside its strongly connected
        // component, so a file in none of more than one file is on no loop,
        // and the search never has to leave the component it starts in.
        // Pruning there changes no answer: a branch that leaves the component
        // cannot come back to `from`, and the order the remaining branches
        // are walked in is the order they were always walked in. What it
        // changes is the cost -- a search per file over everything the file
        // can reach, which on a 10 000-file repository was most of a run.
        let components = self.components(include_type_only);
        let mine = components.get(from)?;
        let within = |next: &RepoRelPath| components.get(next) == Some(mine);
        self.shortest(from, &|reached| reached == from, &within, include_type_only)
            .map(|mut chain| {
                chain.insert(0, from.clone());
                chain
            })
    }

    /// The shortest chain from `from` to a file `target` accepts.
    ///
    /// The chain is the answer, not the fact. *"`apps/api` reaches
    /// `packages/db`"* is not actionable; *"`apps/api` → `packages/orders` →
    /// `packages/db`"* names the edge to cut. Issue #71.
    ///
    /// Direct imports are excluded: a rule about *transitive* reach is about
    /// what a boundary rule cannot already see, and reporting the direct edge
    /// here would report it twice.
    ///
    /// `include_type_only` is the caller's, for the same reason it is on
    /// [`cycle_through`](Self::cycle_through).
    ///
    /// `name` names the target set, and the same name must always mean the
    /// same `target` for the life of this graph: the files that can get to a
    /// target are worked out once per name, by walking back from every target
    /// at once, and every later question with that name is answered from
    /// them. A file that cannot get to any target answers at once, and the
    /// search from one that can never enters a branch that leads nowhere.
    /// Neither changes the answer: a pruned branch could not have reached a
    /// target, and the branches left are walked in the order they always
    /// were, which matters here because a direct import found first is not
    /// reach. A rule's id is the name `import-boundary` uses.
    #[must_use]
    pub fn reaches(
        &self,
        name: &str,
        from: &RepoRelPath,
        target: &dyn Fn(&RepoRelPath) -> bool,
        include_type_only: bool,
    ) -> Option<Vec<RepoRelPath>> {
        let able = self.able_to_reach(name, target, include_type_only);
        if !able.contains(from) {
            return None;
        }
        let chain = self.shortest(
            from,
            &|reached| target(reached),
            &|next| able.contains(next),
            include_type_only,
        )?;
        if chain.len() < 2 {
            return None;
        }
        Some(
            std::iter::once(from.clone())
                .chain(chain)
                .collect::<Vec<_>>(),
        )
    }

    /// Each file on a loop, mapped to the strongly connected component it
    /// shares with the rest of that loop.
    ///
    /// Tarjan's algorithm, iterative so a deep import chain cannot overflow
    /// the stack, and O(files + edges) once. Components of one file are left
    /// out: self-imports are dropped when the graph is built, so a lone file
    /// is on no loop.
    fn components(&self, include_type_only: bool) -> &HashMap<RepoRelPath, usize> {
        let slot = if include_type_only {
            &self.with_types
        } else {
            &self.without_types
        };
        slot.get_or_init(|| self.strongly_connected(include_type_only))
    }

    fn strongly_connected(&self, include_type_only: bool) -> HashMap<RepoRelPath, usize> {
        let followed = |edge: &Edge| include_type_only || !edge.type_only;

        let mut index: HashMap<&RepoRelPath, usize> = HashMap::new();
        let mut low: HashMap<&RepoRelPath, usize> = HashMap::new();
        let mut on_stack: HashSet<&RepoRelPath> = HashSet::new();
        let mut stack: Vec<&RepoRelPath> = Vec::new();
        let mut found: HashMap<RepoRelPath, usize> = HashMap::new();
        let mut next_index = 0;
        let mut next_component = 0;

        for root in self.edges.keys() {
            if index.contains_key(root) {
                continue;
            }
            // Each frame is a file and how many of its edges are done.
            let mut frames: Vec<(&RepoRelPath, usize)> = vec![(root, 0)];
            index.insert(root, next_index);
            low.insert(root, next_index);
            next_index += 1;
            stack.push(root);
            on_stack.insert(root);

            while let Some(frame) = frames.last_mut() {
                let here = frame.0;
                if let Some(edge) = self.out(here).get(frame.1) {
                    frame.1 += 1;
                    if !followed(edge) {
                        continue;
                    }
                    let next = &edge.to;
                    if let Some(&seen) = index.get(next) {
                        if on_stack.contains(next) {
                            let lowest = low.get(here).copied().unwrap_or(seen).min(seen);
                            low.insert(here, lowest);
                        }
                    } else {
                        index.insert(next, next_index);
                        low.insert(next, next_index);
                        next_index += 1;
                        stack.push(next);
                        on_stack.insert(next);
                        frames.push((next, 0));
                    }
                    continue;
                }

                // Every edge of `here` is done: close it, and hand its low
                // link to the file that reached it.
                frames.pop();
                let here_low = low.get(here).copied().unwrap_or_default();
                if let Some(&(parent, _)) = frames.last() {
                    let lowest = low.get(parent).copied().unwrap_or(here_low).min(here_low);
                    low.insert(parent, lowest);
                }
                if Some(&here_low) == index.get(here) {
                    let mut members = Vec::new();
                    while let Some(member) = stack.pop() {
                        on_stack.remove(member);
                        members.push(member);
                        if member == here {
                            break;
                        }
                    }
                    if members.len() > 1 {
                        for member in members {
                            found.insert(member.clone(), next_component);
                        }
                        next_component += 1;
                    }
                }
            }
        }

        found
    }

    /// Every file that can get to a file `target` accepts, the targets
    /// included, under the name the caller gave the target set.
    ///
    /// Worked out once per name and flag by walking every edge backwards from
    /// every target at once: O(files + edges), where asking each file in turn
    /// was a whole-graph search per file.
    pub(crate) fn able_to_reach(
        &self,
        name: &str,
        target: &dyn Fn(&RepoRelPath) -> bool,
        include_type_only: bool,
    ) -> Reaching {
        let key = (name.to_owned(), include_type_only);
        // A poisoned lock only means another thread panicked mid-insert; the
        // map is still a map, and the set is recomputed if it is missing.
        let mut known = self
            .reaching
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if let Some(set) = known.get(&key) {
            return Arc::clone(set);
        }

        let mut backwards: HashMap<&RepoRelPath, Vec<&RepoRelPath>> = HashMap::new();
        let mut files: HashSet<&RepoRelPath> = HashSet::new();
        for (from, edges) in &self.edges {
            files.insert(from);
            for edge in edges {
                files.insert(&edge.to);
                if include_type_only || !edge.type_only {
                    backwards.entry(&edge.to).or_default().push(from);
                }
            }
        }

        let mut reached: HashSet<RepoRelPath> = HashSet::new();
        let mut queue: std::collections::VecDeque<&RepoRelPath> =
            files.into_iter().filter(|file| target(file)).collect();
        for file in &queue {
            reached.insert((*file).clone());
        }
        while let Some(here) = queue.pop_front() {
            for before in backwards.get(here).into_iter().flatten() {
                if reached.insert((*before).clone()) {
                    queue.push_back(before);
                }
            }
        }

        let set = Arc::new(reached);
        known.insert(key, Arc::clone(&set));
        set
    }

    /// Breadth-first search, returning the chain of steps taken.
    ///
    /// The start is never reported as reached on step zero, which is what lets
    /// one implementation answer both questions: a cycle is "reach yourself"
    /// and reachability is "reach one of those", and only the predicate
    /// differs.
    fn shortest(
        &self,
        from: &RepoRelPath,
        accepts: &dyn Fn(&RepoRelPath) -> bool,
        within: &dyn Fn(&RepoRelPath) -> bool,
        include_type_only: bool,
    ) -> Option<Vec<RepoRelPath>> {
        let mut seen: HashSet<&RepoRelPath> = HashSet::new();
        let mut queue: std::collections::VecDeque<Vec<&RepoRelPath>> =
            std::collections::VecDeque::new();

        let followed = |edge: &Edge| (include_type_only || !edge.type_only) && within(&edge.to);

        for next in self.out(from).iter().filter(|edge| followed(edge)) {
            queue.push_back(vec![&next.to]);
        }

        while let Some(chain) = queue.pop_front() {
            let Some(here) = chain.last().copied() else {
                continue;
            };
            if accepts(here) {
                return Some(chain.into_iter().cloned().collect());
            }
            if chain.len() >= MAX_DEPTH || !seen.insert(here) {
                continue;
            }
            for next in self.out(here).iter().filter(|edge| followed(edge)) {
                let mut longer = chain.clone();
                longer.push(&next.to);
                queue.push_back(longer);
            }
        }

        None
    }
}

#[cfg(test)]
mod tests {
    use super::{Edge, FileEdges, ImportGraph, MAX_DEPTH};
    use crate::{
        facts::{FileFacts, ImportFact, Span},
        hash::ContentHash,
        path::RepoRelPath,
    };

    fn path(p: &str) -> RepoRelPath {
        RepoRelPath::new(p).expect("valid path")
    }

    /// Files as `(path, [imports])`, every import resolved and not type-only.
    fn graph(files: &[(&str, &[&str])]) -> ImportGraph {
        ImportGraph::of(files.iter().map(|(from, imports)| {
            FileEdges {
                from: path(from),
                to: imports
                    .iter()
                    .map(|to| Edge {
                        to: path(to),
                        type_only: false,
                    })
                    .collect(),
            }
        }))
    }

    fn names(chain: Option<Vec<RepoRelPath>>) -> Vec<String> {
        chain
            .unwrap_or_default()
            .iter()
            .map(|p| p.as_str().to_owned())
            .collect()
    }

    /// The two-file loop, reported with both ends so a reader can see it
    /// closed.
    #[test]
    fn a_loop_of_two_comes_back_naming_both_ends() {
        let graph = graph(&[("a.ts", &["b.ts"]), ("b.ts", &["a.ts"])]);

        assert_eq!(
            names(graph.cycle_through(&path("a.ts"), true)),
            ["a.ts", "b.ts", "a.ts"]
        );
    }

    /// Breadth-first, so a file that sits on a short loop and a long one is
    /// reported with the short one. The shortest is not always the one to fix
    /// and it is always the one somebody can read.
    #[test]
    fn the_shortest_loop_is_the_one_reported() {
        let graph = graph(&[
            ("a.ts", &["b.ts", "c.ts"]),
            ("b.ts", &["a.ts"]),
            ("c.ts", &["d.ts"]),
            ("d.ts", &["a.ts"]),
        ]);

        assert_eq!(
            names(graph.cycle_through(&path("a.ts"), true)),
            ["a.ts", "b.ts", "a.ts"]
        );
    }

    #[test]
    fn a_graph_with_no_loop_reports_none() {
        let graph = graph(&[("a.ts", &["b.ts"]), ("b.ts", &["c.ts"])]);

        assert!(graph.cycle_through(&path("a.ts"), true).is_none());
    }

    /// A file importing itself is a typo, not an architecture fault, and is
    /// not an edge at all.
    #[test]
    fn a_file_importing_itself_is_not_a_loop() {
        let graph = graph(&[("a.ts", &["a.ts"])]);

        assert!(graph.cycle_through(&path("a.ts"), true).is_none());
    }

    /// The chain is the answer. "`apps/api` reaches `packages/db`" is not
    /// actionable; the path through `packages/orders` names the edge to cut.
    #[test]
    fn reaching_something_comes_back_as_the_whole_chain() {
        let graph = graph(&[
            ("apps/api.ts", &["packages/orders.ts"]),
            ("packages/orders.ts", &["packages/db.ts"]),
        ]);

        assert_eq!(
            names(graph.reaches(
                "db",
                &path("apps/api.ts"),
                &|p| p.as_str() == "packages/db.ts",
                true
            )),
            ["apps/api.ts", "packages/orders.ts", "packages/db.ts"]
        );
    }

    /// A direct import is not transitive reach. `import-boundary` already sees
    /// it, and reporting it here would report one fault twice.
    #[test]
    fn a_direct_import_is_not_reported_as_transitive_reach() {
        let graph = graph(&[("apps/api.ts", &["packages/db.ts"])]);

        assert!(
            graph
                .reaches(
                    "db",
                    &path("apps/api.ts"),
                    &|p| p.as_str() == "packages/db.ts",
                    true
                )
                .is_none()
        );
    }

    /// A chain longer than anybody would read is not walked. Reporting a
    /// forty-file path is technically correct and useless.
    #[test]
    fn a_chain_longer_than_the_limit_is_not_followed() {
        let files: Vec<(String, Vec<String>)> = (0..MAX_DEPTH + 5)
            .map(|i| (format!("f{i}.ts"), vec![format!("f{}.ts", i + 1)]))
            .collect();
        let borrowed: Vec<(&str, Vec<&str>)> = files
            .iter()
            .map(|(f, to)| (f.as_str(), to.iter().map(String::as_str).collect()))
            .collect();
        let as_slices: Vec<(&str, &[&str])> =
            borrowed.iter().map(|(f, to)| (*f, to.as_slice())).collect();

        let graph = graph(&as_slices);
        let far = format!("f{}.ts", MAX_DEPTH + 4);

        assert!(
            graph
                .reaches("far", &path("f0.ts"), &|p| p.as_str() == far, true)
                .is_none()
        );
    }

    /// A type-only edge cannot cause a runtime loop, so the caller decides
    /// whether it is an edge at all — the same choice `import-boundary`
    /// already offers.
    ///
    /// The choice is the *query's*, not the graph's, and one graph answers two
    /// callers who disagree. It has to be: `import-cycle` and
    /// `import-boundary` each carry their own `include_type_only`, and a graph
    /// that baked the flag in would have a run walk the whole repository twice
    /// to answer two questions about the same edges.
    #[test]
    fn one_graph_answers_callers_who_disagree_about_type_only_edges() {
        let graph = ImportGraph::of(
            [
                FileEdges {
                    from: path("a.ts"),
                    to: vec![Edge {
                        to: path("b.ts"),
                        type_only: true,
                    }],
                },
                FileEdges {
                    from: path("b.ts"),
                    to: vec![Edge {
                        to: path("a.ts"),
                        type_only: false,
                    }],
                },
            ]
            .into_iter(),
        );

        assert!(
            graph.cycle_through(&path("a.ts"), false).is_none(),
            "erased at runtime, so not a loop when the caller says so"
        );
        assert!(
            graph.cycle_through(&path("a.ts"), true).is_some(),
            "and a loop at compile time when they say the other thing"
        );
    }

    /// Excluding type-only edges means *not following them*, not following
    /// them instead.
    ///
    /// The test above cannot tell those apart: it has one loop, so a walk that
    /// followed the wrong edges finds nothing either way and reports `None`
    /// for the right answer by accident. Here `a.ts` sits on two loops, one
    /// made of `import type` and one not, and the caller who excluded type
    /// imports must come back with the *value* loop — naming which edges were
    /// walked rather than only how many.
    #[test]
    fn excluding_type_only_edges_follows_the_value_ones() {
        let graph = ImportGraph::of(
            [
                FileEdges {
                    from: path("a.ts"),
                    to: vec![
                        Edge {
                            to: path("b.ts"),
                            type_only: true,
                        },
                        Edge {
                            to: path("c.ts"),
                            type_only: false,
                        },
                    ],
                },
                FileEdges {
                    from: path("b.ts"),
                    to: vec![Edge {
                        to: path("a.ts"),
                        type_only: true,
                    }],
                },
                FileEdges {
                    from: path("c.ts"),
                    to: vec![Edge {
                        to: path("a.ts"),
                        type_only: false,
                    }],
                },
            ]
            .into_iter(),
        );

        assert_eq!(
            names(graph.cycle_through(&path("a.ts"), false)),
            ["a.ts", "c.ts", "a.ts"],
            "the loop through the `import type` edge is the one being skipped"
        );
    }

    /// The facts a run already has, reduced to what the graph needs.
    ///
    /// An import that did not resolve is not an edge: a boundary rule cannot
    /// see it either, and inventing a destination for it would have the graph
    /// report a chain through a file nobody wrote.
    #[test]
    fn only_imports_that_landed_somewhere_become_edges() {
        let mut facts = FileFacts::unparsed(path("a.ts"), ContentHash::of(b"source"));
        for (specifier, resolved, type_only) in [
            ("./b", Some(path("b.ts")), false),
            ("./types", Some(path("types.ts")), true),
            ("@org/never-installed", None, false),
        ] {
            facts.imports.push(ImportFact {
                specifier: specifier.to_owned(),
                resolved,
                type_only,
                names: Vec::new(),
                span: Span::new(0, 10),
            });
        }

        let edges = FileEdges::of(&facts);

        assert_eq!(edges.from, path("a.ts"));
        assert_eq!(
            edges.to,
            vec![
                Edge {
                    to: path("b.ts"),
                    type_only: false,
                },
                Edge {
                    to: path("types.ts"),
                    type_only: true,
                },
            ],
            "the unresolved specifier is not an edge, and the type-only one is \
             an edge the query decides about"
        );
    }

    /// The search as it was before components, kept as the oracle: every
    /// loop the pruned search reports, chain for chain, is the one this
    /// reports. Only `within` differs, so this is `shortest` with nothing
    /// pruned.
    fn unpruned(graph: &ImportGraph, from: &RepoRelPath, types: bool) -> Option<Vec<RepoRelPath>> {
        graph
            .shortest(from, &|reached| reached == from, &|_| true, types)
            .map(|mut chain| {
                chain.insert(0, from.clone());
                chain
            })
    }

    /// `reaches` as it was before it pruned, kept as the oracle.
    fn reaches_unpruned(
        graph: &ImportGraph,
        from: &RepoRelPath,
        target: &dyn Fn(&RepoRelPath) -> bool,
        types: bool,
    ) -> Option<Vec<RepoRelPath>> {
        let chain = graph.shortest(from, &|reached| target(reached), &|_| true, types)?;
        if chain.len() < 2 {
            return None;
        }
        Some(std::iter::once(from.clone()).chain(chain).collect())
    }

    /// Pruning `reaches` to the files that can get to a target changes the
    /// cost and nothing else -- including the rule that a direct import is
    /// not reach, which makes the answer depend on what is found *first*.
    /// Hundreds of generated graphs, a different target set for each, every
    /// file asked, both settings of the flag.
    #[test]
    fn pruning_reach_to_files_that_can_get_there_reports_what_the_whole_search_did() {
        let mut state: u64 = 0x9e37_79b9_7f4a_7c15;
        let mut random = |below: u64| {
            state ^= state << 13;
            state ^= state >> 7;
            state ^= state << 17;
            state % below
        };

        for round in 0..300 {
            let files = 3 + random(14);
            let name = |n: u64| path(&format!("f{n}.ts"));
            let graph = ImportGraph::of((0..files).map(|from| {
                FileEdges {
                    from: name(from),
                    to: (0..random(4))
                        .map(|_| Edge {
                            to: name(random(files)),
                            type_only: random(4) == 0,
                        })
                        .collect(),
                }
            }));
            let targets: Vec<RepoRelPath> =
                (0..files).filter(|_| random(5) == 0).map(name).collect();
            let target = |p: &RepoRelPath| targets.contains(p);

            for file in 0..files {
                for types in [true, false] {
                    assert_eq!(
                        graph.reaches(&format!("round-{round}"), &name(file), &target, types),
                        reaches_unpruned(&graph, &name(file), &target, types),
                        "round {round}, f{file}.ts, include_type_only = {types}"
                    );
                }
            }
        }
    }

    /// The set of files that can get to a target is worked out once per name
    /// and flag, and a second name is a second set: one rule's targets never
    /// answer for another's.
    #[test]
    fn each_named_target_set_is_its_own() {
        let graph = graph(&[
            ("a.ts", &["b.ts"]),
            ("b.ts", &["c.ts"]),
            ("x.ts", &["y.ts"]),
            ("y.ts", &["z.ts"]),
        ]);

        let is_c = |p: &RepoRelPath| p.as_str() == "c.ts";
        let to_c = graph.reaches("to-c", &path("a.ts"), &is_c, true);
        let to_z = graph.reaches("to-z", &path("x.ts"), &|p| p.as_str() == "z.ts", true);
        assert_eq!(names(to_c), ["a.ts", "b.ts", "c.ts"]);
        assert_eq!(names(to_z), ["x.ts", "y.ts", "z.ts"]);

        // Asked again by the same name: the set already worked out answers.
        let able = graph.able_to_reach("to-c", &is_c, true);
        let mut members: Vec<&str> = able.iter().map(RepoRelPath::as_str).collect();
        members.sort_unstable();
        assert_eq!(members, ["a.ts", "b.ts", "c.ts"]);
    }

    /// Pruning to a file's component changes the cost and nothing else.
    /// Hundreds of small graphs, dense enough to hold several components each
    /// and loops of every length up to the depth limit, some edges
    /// type-only, both settings of the flag, every file asked.
    #[test]
    fn pruning_to_a_component_reports_exactly_what_the_whole_search_did() {
        let mut state: u64 = 0x2545_f491_4f6c_dd1d;
        let mut random = |below: u64| {
            state ^= state << 13;
            state ^= state >> 7;
            state ^= state << 17;
            state % below
        };

        for _ in 0..300 {
            let files = 3 + random(14);
            let name = |n: u64| path(&format!("f{n}.ts"));
            let graph = ImportGraph::of((0..files).map(|from| {
                FileEdges {
                    from: name(from),
                    to: (0..random(4))
                        .map(|_| Edge {
                            to: name(random(files)),
                            type_only: random(4) == 0,
                        })
                        .collect(),
                }
            }));

            for file in 0..files {
                for types in [true, false] {
                    assert_eq!(
                        graph.cycle_through(&name(file), types),
                        unpruned(&graph, &name(file), types),
                        "f{file}.ts, include_type_only = {types}"
                    );
                }
            }
        }
    }

    /// A file that reaches a loop is not on it. The search from it used to
    /// walk the whole loop to find that out; now it is answered by the file
    /// not being in a component at all.
    #[test]
    fn a_file_that_reaches_a_loop_is_not_on_it() {
        let graph = graph(&[
            ("a.ts", &["b.ts"]),
            ("b.ts", &["c.ts"]),
            ("c.ts", &["b.ts"]),
        ]);

        assert_eq!(
            names(graph.cycle_through(&path("a.ts"), true)),
            Vec::<String>::new()
        );
        assert_eq!(
            names(graph.cycle_through(&path("b.ts"), true)),
            ["b.ts", "c.ts", "b.ts"]
        );
    }

    /// Only files on a loop are in a component, two loops are two
    /// components, and a file importing nothing back is in none.
    #[test]
    fn a_component_holds_the_files_of_one_loop_and_no_lone_file() {
        let graph = graph(&[
            ("a.ts", &["b.ts"]),
            ("b.ts", &["a.ts", "c.ts"]),
            ("c.ts", &["d.ts"]),
            ("d.ts", &["e.ts"]),
            ("e.ts", &["d.ts"]),
            ("lone.ts", &["a.ts"]),
        ]);

        let components = graph.components(true);
        let of = |p: &str| components.get(&path(p)).copied();

        assert_eq!(components.len(), 4, "{components:?}");
        assert_eq!(of("a.ts"), of("b.ts"));
        assert_eq!(of("d.ts"), of("e.ts"));
        assert_ne!(of("a.ts"), of("d.ts"));
        assert_eq!(of("c.ts"), None, "on the way between two loops, on neither");
        assert_eq!(of("lone.ts"), None);
    }

    /// The flag is part of the question: a loop closed only by a type import
    /// is a component when type imports count, and is not when they do not.
    #[test]
    fn a_loop_closed_by_a_type_import_is_a_component_only_when_types_count() {
        let graph = ImportGraph::of(
            [
                FileEdges {
                    from: path("a.ts"),
                    to: vec![Edge {
                        to: path("b.ts"),
                        type_only: false,
                    }],
                },
                FileEdges {
                    from: path("b.ts"),
                    to: vec![Edge {
                        to: path("a.ts"),
                        type_only: true,
                    }],
                },
            ]
            .into_iter(),
        );

        assert_eq!(graph.components(true).len(), 2);
        assert!(graph.components(false).is_empty());
    }
}

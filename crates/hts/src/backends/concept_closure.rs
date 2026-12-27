//! Walking a code system's hierarchy to fill its `concept_closure` rows,
//! shared by both backends. Each one loads the hierarchy and stores the pairs;
//! which pairs there are, and how many are allowed, is decided here.

use std::collections::{HashMap, VecDeque};

use crate::error::HtsError;

/// Most `(ancestor, descendant)` rows the closure of one code system may
/// take. SNOMED CT takes about 20 million. A long chain or a dense
/// polyhierarchy grows with the square of its concepts, so a small upload
/// could otherwise fill the disk.
pub(crate) const MAX_CLOSURE_ROWS: usize = 200_000_000;

/// Most closure rows a code system written with `POST` or `PUT` may take,
/// because they are built inside the request with the write lock held. On
/// SQLite that is about 220 MB and 1.7 s, estimated by ratio from 4.5 million
/// rows measured at 980 MB and 7.6 s.
pub(crate) const MAX_REST_CLOSURE_ROWS: usize = 1_000_000;

/// What building the missing closures came to.
#[derive(Debug, Default)]
pub struct ClosureRebuild {
    /// How many code systems got their closure.
    pub rebuilt: usize,
    /// `url|version` of the ones measured in this call and refused for the
    /// size of their closure.
    pub refused: Vec<String>,
    /// `url|version` of the ones refused before and not written since, which
    /// were not measured again.
    pub still_refused: Vec<String>,
}

impl ClosureRebuild {
    /// Whether the call changed what a request that needs a closure answers.
    pub(crate) fn changed_answers(&self) -> bool {
        self.rebuilt > 0 || !self.refused.is_empty()
    }

    /// The number rebuilt, or [`HtsError::TooCostly`] with the
    /// [`Self::refusal`].
    pub(crate) fn into_result(self) -> Result<usize, HtsError> {
        self.refusal()
            .map_or(Ok(self.rebuilt), |reason| Err(HtsError::TooCostly(reason)))
    }

    /// A message naming the code systems refused in this call, if any.
    pub fn refusal(&self) -> Option<String> {
        /// How many of them the message names.
        const NAMED: usize = 10;
        if self.refused.is_empty() {
            return None;
        }
        let more = match self.refused.len().saturating_sub(NAMED) {
            0 => String::new(),
            n => format!(" and {n} more"),
        };
        Some(format!(
            "The hierarchy is too large to index, so requests that need the index are refused \
             for {}{more}",
            self.refused[..self.refused.len().min(NAMED)].join(", ")
        ))
    }
}

/// The answer to a request that needs the closure of `canonical`
/// (`url|version`), which was refused for its size.
pub(crate) fn refused_closure(canonical: &str) -> HtsError {
    HtsError::TooCostly(format!(
        "The hierarchy of CodeSystem '{canonical}' is too large to index, so requests that \
         need the index are refused. Load a smaller version of the code system to use them"
    ))
}

/// Names the code system in the refusal of its hierarchy.
pub(crate) fn refusal_of(url: &str, error: HtsError) -> HtsError {
    match error {
        HtsError::TooCostly(reason) => {
            HtsError::TooCostly(format!("CodeSystem '{url}' was not imported: {reason}"))
        }
        other => other,
    }
}

/// Names the code system in the refusal of its hierarchy by a REST write, and
/// says how to load it.
pub(crate) fn rest_refusal_of(url: &str, error: HtsError) -> HtsError {
    match error {
        HtsError::TooCostly(reason) => HtsError::TooCostly(format!(
            "CodeSystem '{url}' was not stored: {reason}. Load it with `hts import` or \
             POST /import, which accept up to {MAX_CLOSURE_ROWS}"
        )),
        other => other,
    }
}

/// Runs `work`, which takes long and never awaits, so that a worker thread of
/// a multi-threaded runtime hands its other tasks over first. Runs it as it is
/// on a current-thread runtime, where `block_in_place` panics, and outside of
/// a runtime. On a `spawn_blocking` thread `block_in_place` does nothing more.
fn off_the_worker<T>(work: impl FnOnce() -> T) -> T {
    use tokio::runtime::{Handle, RuntimeFlavor};
    match Handle::try_current().map(|handle| handle.runtime_flavor()) {
        Ok(RuntimeFlavor::MultiThread) => tokio::task::block_in_place(work),
        _ => work(),
    }
}

/// A code system's hierarchy, with the concepts as positions in the list it
/// was built from.
pub(crate) struct Hierarchy<'a> {
    positions: HashMap<&'a str, usize>,
    children: Vec<Vec<usize>>,
}

impl<'a> Hierarchy<'a> {
    pub(crate) fn new(concepts: &'a [String]) -> Self {
        Self {
            positions: concepts
                .iter()
                .enumerate()
                .map(|(i, code)| (code.as_str(), i))
                .collect(),
            children: vec![Vec::new(); concepts.len()],
        }
    }

    /// Adds an edge. One that names an unknown concept is ignored.
    pub(crate) fn add_edge(&mut self, parent: &str, child: &str) {
        if let (Some(&parent), Some(&child)) =
            (self.positions.get(parent), self.positions.get(child))
        {
            self.children[parent].push(child);
        }
    }

    /// Refuses a hierarchy whose closure takes more than `limit` rows.
    ///
    /// Counting walks the hierarchy once more than storing alone would, all
    /// in memory: for SNOMED CT that is about a second beside the tens of
    /// seconds its rows take to write, and nothing is written for a code
    /// system that is refused. On a multi-threaded runtime the walk does not
    /// keep a worker from its other tasks.
    ///
    /// # Errors
    ///
    /// [`HtsError::TooCostly`].
    pub(crate) fn ensure_closure_within(&self, limit: usize) -> Result<(), HtsError> {
        off_the_worker(|| self.count_closure(limit))
    }

    fn count_closure(&self, limit: usize) -> Result<(), HtsError> {
        let mut walk = Walk::new(self);
        let mut rows = 0usize;
        for ancestor in 0..self.children.len() {
            rows = rows.saturating_add(walk.descendants(ancestor).len());
            if rows > limit {
                return Err(HtsError::TooCostly(format!(
                    "The code system's hierarchy has more than {limit} \
                     ancestor-descendant pairs"
                )));
            }
        }
        Ok(())
    }
}

/// Breadth-first walks over a [`Hierarchy`], one ancestor at a time.
///
/// A generation counter replaces a visited set: the walk from the concept at
/// position `i` marks what it reaches with `i + 1`, which no other walk uses,
/// so nothing has to be reset in between.
pub(crate) struct Walk<'a> {
    children: &'a [Vec<usize>],
    seen: Vec<usize>,
    queue: VecDeque<usize>,
    reached: Vec<usize>,
    /// Whether the last walk came back to the concept it started from.
    in_cycle: bool,
}

impl<'a> Walk<'a> {
    pub(crate) fn new(hierarchy: &'a Hierarchy<'_>) -> Self {
        Self {
            children: &hierarchy.children,
            seen: vec![0; hierarchy.children.len()],
            queue: VecDeque::new(),
            reached: Vec::new(),
            in_cycle: false,
        }
    }

    /// The positions of every concept below `ancestor`, itself included and
    /// each one once, also in a cyclic hierarchy. Walk each ancestor once.
    pub(crate) fn descendants(&mut self, ancestor: usize) -> &[usize] {
        let generation = ancestor + 1;
        self.in_cycle = false;
        self.reached.clear();
        self.seen[ancestor] = generation;
        self.queue.push_back(ancestor);
        while let Some(concept) = self.queue.pop_front() {
            self.reached.push(concept);
            for &child in &self.children[concept] {
                if child == ancestor {
                    self.in_cycle = true;
                } else if self.seen[child] != generation {
                    self.seen[child] = generation;
                    self.queue.push_back(child);
                }
            }
        }
        &self.reached
    }

    /// Whether the concept the last walk started from is below itself: an
    /// edge led back to it, so it is a member of a cycle (#4131).
    pub(crate) fn started_in_a_cycle(&self) -> bool {
        self.in_cycle
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn codes(codes: &[&str]) -> Vec<String> {
        codes.iter().map(|code| code.to_string()).collect()
    }

    #[test]
    fn descendants_are_reached_once_through_a_diamond_and_a_cycle() {
        let concepts = codes(&["a", "b", "c", "d"]);
        let mut hierarchy = Hierarchy::new(&concepts);
        for (parent, child) in [("a", "b"), ("a", "c"), ("b", "d"), ("c", "d"), ("d", "b")] {
            hierarchy.add_edge(parent, child);
        }
        hierarchy.add_edge("a", "unknown");
        let mut walk = Walk::new(&hierarchy);
        assert_eq!(walk.descendants(0), [0, 1, 2, 3]);
        assert_eq!(walk.descendants(1), [1, 3]);
        assert_eq!(walk.descendants(2), [2, 3, 1]);
        assert_eq!(walk.descendants(3), [3, 1]);
        assert!(walk.started_in_a_cycle());
        walk.descendants(0);
        assert!(!walk.started_in_a_cycle());
    }

    #[test]
    fn a_rebuild_that_refused_a_system_is_an_error_that_names_it() {
        let rebuild = |refused: usize| ClosureRebuild {
            rebuilt: 2,
            refused: (0..refused).map(|i| format!("http://x/{i}|1")).collect(),
            still_refused: vec!["http://x/before|1".into()],
        };
        assert_eq!(rebuild(0).into_result().unwrap(), 2);
        assert!(rebuild(0).changed_answers());
        let nothing_new = |refused: usize| ClosureRebuild {
            rebuilt: 0,
            ..rebuild(refused)
        };
        assert!(!nothing_new(0).changed_answers());
        assert!(nothing_new(1).changed_answers());
        let error = rebuild(11).into_result().unwrap_err();
        assert!(matches!(error, HtsError::TooCostly(_)), "{error}");
        let text = error.to_string();
        assert!(text.contains("http://x/9|1 and 1 more"), "{text}");
        assert!(!text.contains("http://x/10|1"), "{text}");
        assert!(!text.contains("before"), "{text}");
    }

    #[test]
    fn the_closure_is_counted_exactly_at_the_limit() {
        let concepts = codes(&["a", "b", "c"]);
        let mut hierarchy = Hierarchy::new(&concepts);
        hierarchy.add_edge("a", "b");
        hierarchy.add_edge("b", "c");
        hierarchy.ensure_closure_within(6).unwrap();
        let refused = hierarchy.ensure_closure_within(5);
        assert!(
            matches!(refused, Err(HtsError::TooCostly(_))),
            "{refused:?}"
        );
    }

    #[test]
    fn the_closure_is_counted_in_and_out_of_every_runtime() {
        fn count() {
            let concepts = codes(&["a", "b"]);
            let mut hierarchy = Hierarchy::new(&concepts);
            hierarchy.add_edge("a", "b");
            hierarchy.ensure_closure_within(3).unwrap();
            assert!(hierarchy.ensure_closure_within(2).is_err());
        }
        count();
        for mut runtime in [
            tokio::runtime::Builder::new_current_thread(),
            tokio::runtime::Builder::new_multi_thread(),
        ] {
            runtime.build().unwrap().block_on(async {
                count();
                tokio::spawn(async { count() }).await.unwrap();
                tokio::task::spawn_blocking(count).await.unwrap();
            });
        }
    }
}

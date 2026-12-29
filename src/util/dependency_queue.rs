//! A graph-like structure used to represent a set of dependencies and in what
//! order they should be built.
//!
//! This structure is used to store the dependency graph and dynamically update
//! it to figure out when a dependency should be built.
//!
//! Dependencies in this queue are represented as a (node, edge) pair. This is
//! used to model nodes which produce multiple outputs at different times but
//! some nodes may only require one of the outputs and can start before the
//! whole node is finished.

use std::collections::BinaryHeap;
use std::hash::Hash;

use cargo_util::collections::{HashMap, HashSet};

use crate::util::Unhashed;

// The old linear scan chose the last maximum in dep_map iteration order.
// Preserve that tie break even when jobs become ready in a different order.
type Rank = (usize, usize); // (priority, dep_map index)

#[derive(Debug)]
pub struct DependencyQueue<N: Hash + Eq, E: Hash + Eq, V> {
    /// A list of all known keys to build.
    ///
    /// The value of the hash map is list of dependencies which still need to be
    /// built before the package can be built. Note that the set is dynamically
    /// updated as more dependencies are built.
    dep_map: HashMap<N, (HashSet<(N, E)>, V)>,

    /// A reverse mapping of a package to all packages that depend on that
    /// package.
    ///
    /// This map is statically known and does not get updated throughout the
    /// lifecycle of the `DependencyQueue`.
    ///
    /// This is sort of like a `HashMap<(N, E), HashSet<N>>` map, but more
    /// easily indexable with just an `N`
    reverse_dep_map: HashMap<N, HashMap<E, HashSet<N>>>,

    /// The relative priority of this package. Higher values should be scheduled sooner.
    priority: HashMap<N, Rank>,

    /// Each node enters once, when its last dependency is satisfied.
    /// Ranks are unique, so the node itself need not implement Ord.
    ready: BinaryHeap<(Rank, Unhashed<N>)>,

    /// An expected cost for building this package. Used to determine priority.
    cost: HashMap<N, usize>,
}

impl<N: Hash + Eq, E: Hash + Eq, V> Default for DependencyQueue<N, E, V> {
    fn default() -> DependencyQueue<N, E, V> {
        DependencyQueue::new()
    }
}

impl<N: Hash + Eq, E: Hash + Eq, V> DependencyQueue<N, E, V> {
    /// Creates a new dependency queue with 0 packages.
    pub fn new() -> DependencyQueue<N, E, V> {
        DependencyQueue {
            dep_map: HashMap::default(),
            reverse_dep_map: HashMap::default(),
            priority: HashMap::default(),
            ready: BinaryHeap::new(),
            cost: HashMap::default(),
        }
    }
}

impl<N: Hash + Eq + Clone, E: Eq + Hash + Clone, V> DependencyQueue<N, E, V> {
    /// Adds a new node and its dependencies to this queue.
    ///
    /// The `key` specified is a new node in the dependency graph, and the node
    /// depend on all the dependencies iterated by `dependencies`. Each
    /// dependency is a node/edge pair, where edges can be thought of as
    /// productions from nodes (aka if it's just `()` it's just waiting for the
    /// node to finish).
    ///
    /// An optional `value` can also be associated with `key` which is reclaimed
    /// when the node is ready to go.
    ///
    /// The cost parameter can be used to hint at the relative cost of building
    /// this node. This implementation does not care about the units of this value, so
    /// the calling code is free to use whatever they'd like. In general, higher cost
    /// nodes are expected to take longer to build.
    pub fn queue(
        &mut self,
        key: N,
        value: V,
        dependencies: impl IntoIterator<Item = (N, E)>,
        cost: usize,
    ) {
        assert!(!self.dep_map.contains_key(&key));

        let mut my_dependencies = HashSet::default();
        for (dep, edge) in dependencies {
            my_dependencies.insert((dep.clone(), edge.clone()));
            self.reverse_dep_map
                .entry(dep)
                .or_insert_with(HashMap::default)
                .entry(edge)
                .or_insert_with(HashSet::default)
                .insert(key.clone());
        }
        self.dep_map.insert(key.clone(), (my_dependencies, value));
        self.cost.insert(key, cost);
    }

    /// All nodes have been added, calculate some internal metadata and prepare
    /// for `dequeue`.
    pub fn queue_finished(&mut self) {
        self.queue_finished_with(|_, _| 0);
    }

    /// Add a bounded priority adjustment for a node and its complete set
    /// of transitive consumers. The set includes the node itself.
    pub(crate) fn queue_finished_with(&mut self, bonus: impl Fn(&N, &[&N]) -> usize) {
        // Number nodes for this pass so that unions need no hashing or key
        // clones. Count each output separately, just as in dep_map.
        let nodes: Vec<_> = self
            .dep_map
            .iter()
            .map(|(key, (deps, _))| (key, self.cost[key], deps))
            .collect();
        let indices: HashMap<_, _> = nodes.iter().map(|&(key, _, _)| key).zip(0..).collect();
        let mut ready = Vec::new();
        let mut remaining = Vec::with_capacity(nodes.len());
        for (i, &(key, _, _)) in nodes.iter().enumerate() {
            let count: usize = self
                .reverse_dep_map
                .get(key)
                .into_iter()
                .flat_map(|outputs| outputs.values())
                .map(|units| units.len())
                .sum();
            remaining.push(count);
            if count == 0 {
                ready.push(i);
            }
        }

        // Work from consumers back to producers. Store the inclusive sets
        // consecutively so each direct consumer's set can be reused without
        // walking all its downstream edges again.
        let mut ranges = vec![0..0; nodes.len()];
        let mut members = Vec::with_capacity(nodes.len());
        let mut seen = vec![usize::MAX; nodes.len()];
        let mut consumers = Vec::new();
        self.priority.clear();
        self.priority.reserve(nodes.len());
        self.ready.clear();
        while let Some(root) = ready.pop() {
            let (key, cost, deps) = nodes[root];
            let start = members.len();
            members.push(root);
            consumers.clear();
            consumers.push(key);
            // The producer contributes both separately and in its own set.
            let mut total = cost + cost;
            let outputs = self
                .reverse_dep_map
                .get(key)
                .into_iter()
                .flat_map(|outputs| outputs.values());
            for next in outputs.flatten() {
                for pos in ranges[indices[next]].clone() {
                    let i = members[pos];
                    // A unique stamp per producer deduplicates overlapping
                    // paths and consumers waiting on multiple outputs.
                    if seen[i] != root {
                        seen[i] = root;
                        members.push(i);
                        consumers.push(nodes[i].0);
                        total += nodes[i].1;
                    }
                }
            }
            ranges[root] = start..members.len();
            let rank = (total + bonus(key, &consumers), root);
            self.priority.insert(key.clone(), rank);
            if deps.is_empty() {
                self.ready.push((rank, Unhashed(key.clone())));
            }
            for (dep, _) in deps {
                if let Some(&i) = indices.get(dep) {
                    remaining[i] -= 1;
                    if remaining[i] == 0 {
                        ready.push(i);
                    }
                }
            }
        }
        assert_eq!(self.priority.len(), nodes.len(), "cycle in DependencyQueue");
    }

    /// Reuse the transitive cost computed by `queue_finished` before
    /// dequeuing any work. Querying a priority never changes readiness.
    pub(crate) fn priority(&self, key: &N) -> usize {
        self.priority[key].0
    }

    /// Dequeues a package that is ready to be built.
    ///
    /// A package is ready to be built when it has 0 un-built dependencies. If
    /// `None` is returned then no packages are ready to be built.
    pub fn dequeue(&mut self) -> Option<(N, V, usize)> {
        let ((priority, _), Unhashed(key)) = self.ready.pop()?;
        let (_, data) = self.dep_map.remove(&key).unwrap();
        Some((key, data, priority))
    }

    /// Returns `true` if there are remaining packages to be built.
    pub fn is_empty(&self) -> bool {
        self.dep_map.is_empty()
    }

    /// Returns the number of remaining packages to be built.
    pub fn len(&self) -> usize {
        self.dep_map.len()
    }

    /// Indicate that something has finished.
    ///
    /// Calling this function indicates that the `node` has produced `edge`. All
    /// remaining work items which only depend on this node/edge pair are now
    /// candidates to start their job.
    ///
    /// Returns the nodes that are now allowed to be dequeued as a result of
    /// finishing this node.
    pub fn finish(&mut self, node: &N, edge: &E) -> Vec<&N> {
        // hashset<Node>
        let reverse_deps = self.reverse_dep_map.get(node).and_then(|map| map.get(edge));
        let Some(reverse_deps) = reverse_deps else {
            return Vec::new();
        };
        let key = (node.clone(), edge.clone());
        let mut result = Vec::new();
        for dep in reverse_deps.iter() {
            let edges = &mut self.dep_map.get_mut(dep).unwrap().0;
            assert!(edges.remove(&key));
            if edges.is_empty() {
                // An external input can arrive before queue_finished. In that
                // case the planning pass will enqueue this dependency.
                if let Some(&rank) = self.priority.get(dep) {
                    self.ready.push((rank, Unhashed(dep.clone())));
                }
                result.push(dep);
            }
        }
        result
    }
}

#[cfg(test)]
mod test {
    use super::DependencyQueue;

    #[test]
    fn external_input_finishes_before_planning() {
        let mut q = DependencyQueue::new();
        q.queue(1, (), [(0, ())], 1);
        assert_eq!(q.finish(&0, &()), [&1]);
        q.queue_finished();
        assert_eq!(q.dequeue(), Some((1, (), 2)));
        assert_eq!(q.dequeue(), None);
    }

    #[test]
    fn ties_follow_map_order_across_wakeups_and_replanning() {
        let mut q = DependencyQueue::new();
        q.queue(0, (), [], 1);
        for i in 1..32 {
            q.queue(i, (), [(0, i), (0, i)], 1);
        }
        q.queue_finished();
        q.queue_finished();
        assert_eq!(q.dequeue(), Some((0, (), 33)));
        let expected: Vec<_> = q.dep_map.keys().copied().collect();
        for &i in expected.iter().rev() {
            assert_eq!(q.finish(&0, &i), [&i]);
        }
        for i in expected.into_iter().rev() {
            assert_eq!(q.dequeue(), Some((i, (), 2)));
        }
        assert_eq!(q.dequeue(), None);
    }

    #[test]
    fn ready_order_matches_scan_with_interleaved_outputs() {
        use rand::{RngExt, SeedableRng, rngs::StdRng};

        let mut rng = StdRng::seed_from_u64(42);
        for size in 1..64 {
            let mut q = DependencyQueue::new();
            for i in 0..size {
                let deps = (0..i)
                    .flat_map(|j| [(j, false), (j, true)])
                    .filter(|_| rng.random_ratio(1, 12));
                q.queue(i, i, deps, i % 4);
            }
            q.queue_finished();
            let mut pending = Vec::new();
            while !q.is_empty() || !pending.is_empty() {
                let expected = q
                    .dep_map
                    .iter()
                    .filter(|(_, (deps, _))| deps.is_empty())
                    .map(|(&k, (_, v))| (k, *v, q.priority(&k)))
                    .max_by_key(|&(_, _, priority)| priority);
                assert_eq!(q.dequeue(), expected);
                if let Some((k, _, _)) = expected {
                    pending.extend([(k, false), (k, true)]);
                }
                if expected.is_none() || rng.random_bool(0.5) {
                    let (key, edge) = pending.swap_remove(rng.random_range(0..pending.len()));
                    q.finish(&key, &edge);
                }
            }
        }
    }

    #[test]
    fn distinct_consumers_across_outputs_and_diamonds() {
        let mut q = DependencyQueue::new();
        q.queue(0, (), [], 3);
        q.queue(1, (), [(0, "metadata")], 5);
        q.queue(2, (), [(0, "objects"), (0, "metadata")], 7);
        q.queue(3, (), [(0, "objects"), (1, "objects"), (2, "objects")], 11);
        q.queue(4, (), [], 0);
        let expected: &[&[usize]] = &[&[0, 1, 2, 3], &[1, 3], &[2, 3], &[3], &[4]];
        q.queue_finished_with(|&key, consumers| {
            let mut ids: Vec<_> = consumers.iter().map(|&&id| id).collect();
            ids.sort_unstable();
            assert_eq!(ids, expected[key]);
            ids.len()
        });
        for (id, priority) in [33, 23, 27, 23, 1].into_iter().enumerate() {
            assert_eq!(q.priority(&id), priority);
        }
        assert_eq!(q.dequeue(), Some((0, (), 33)));
        q.finish(&0, &"metadata");
        assert_eq!(q.dequeue(), Some((1, (), 23)));
        assert_eq!(q.dequeue(), Some((4, (), 1)));
        assert_eq!(q.dequeue(), None);
        q.finish(&0, &"objects");
        assert_eq!(q.dequeue(), Some((2, (), 27)));
    }

    #[test]
    fn linked_consumers_of_a_metadata_chain() {
        let mut q = DependencyQueue::new();
        let depth = 16;
        let targets = 8;
        q.queue(0, (), [], 1);
        for i in 1..depth {
            q.queue(i, (), [(i - 1, "metadata")], 1);
        }
        for i in depth..depth + targets {
            q.queue(i, (), (0..depth).map(|j| (j, "objects")), 2);
        }
        q.queue_finished();
        for i in 0..depth {
            assert_eq!(q.priority(&i), 1 + depth - i + 2 * targets);
        }
        for i in depth..depth + targets {
            assert_eq!(q.priority(&i), 4);
        }
    }

    #[test]
    #[should_panic(expected = "cycle in DependencyQueue")]
    fn cycle_below_an_acyclic_root() {
        let mut q = DependencyQueue::new();
        q.queue(0, (), [], 1);
        q.queue(1, (), [(0, ()), (2, ())], 1);
        q.queue(2, (), [(1, ())], 1);
        q.queue_finished();
    }

    #[test]
    fn deep_first_equal_cost() {
        let mut q = DependencyQueue::new();

        q.queue(1, (), vec![], 1);
        q.queue(2, (), vec![(1, ())], 1);
        q.queue(3, (), vec![], 1);
        q.queue(4, (), vec![(2, ()), (3, ())], 1);
        q.queue(5, (), vec![(4, ()), (3, ())], 1);
        q.queue_finished();

        assert_eq!(q.dequeue(), Some((1, (), 5)));
        assert_eq!(q.dequeue(), Some((3, (), 4)));
        assert_eq!(q.dequeue(), None);
        q.finish(&3, &());
        assert_eq!(q.dequeue(), None);
        q.finish(&1, &());
        assert_eq!(q.dequeue(), Some((2, (), 4)));
        assert_eq!(q.dequeue(), None);
        q.finish(&2, &());
        assert_eq!(q.dequeue(), Some((4, (), 3)));
        assert_eq!(q.dequeue(), None);
        q.finish(&4, &());
        assert_eq!(q.dequeue(), Some((5, (), 2)));
    }

    #[test]
    fn sort_by_highest_cost() {
        let mut q = DependencyQueue::new();

        q.queue(1, (), vec![], 1);
        q.queue(2, (), vec![(1, ())], 1);
        q.queue(3, (), vec![], 4);
        q.queue(4, (), vec![(2, ()), (3, ())], 1);
        q.queue_finished();

        assert_eq!(q.dequeue(), Some((3, (), 9)));
        assert_eq!(q.dequeue(), Some((1, (), 4)));
        assert_eq!(q.dequeue(), None);
        q.finish(&3, &());
        assert_eq!(q.dequeue(), None);
        q.finish(&1, &());
        assert_eq!(q.dequeue(), Some((2, (), 3)));
        assert_eq!(q.dequeue(), None);
        q.finish(&2, &());
        assert_eq!(q.dequeue(), Some((4, (), 2)));
        assert_eq!(q.dequeue(), None);
        q.finish(&4, &());
        assert_eq!(q.dequeue(), None);
    }
}

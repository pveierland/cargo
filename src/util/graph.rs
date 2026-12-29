use std::borrow::Borrow;
use std::collections::{BTreeMap, BTreeSet, VecDeque};
use std::fmt;
use std::rc::Rc;

pub struct Graph<N: Clone, E: Clone> {
    nodes: OrderedMap<N, OrderedMap<N, E>>,
}

/// Both variants share storage on clone and iterate in key order.
/// A tree is cheaper to build and traverse when it stays unshared during
/// construction. Persistent maps can share subtrees across writes.
#[derive(Clone)]
enum OrderedMap<N: Clone, E: Clone> {
    Tree(Rc<BTreeMap<N, E>>),
    Persistent(im_rc::OrdMap<N, E>),
}

impl<N: Clone + Ord, E: Clone + Eq> PartialEq for OrderedMap<N, E> {
    fn eq(&self, other: &Self) -> bool {
        self.iter().eq(other.iter())
    }
}

impl<N: Clone + Ord, E: Clone + Eq> Eq for OrderedMap<N, E> {}

impl<N: Clone + Ord, E: Clone> std::ops::Index<&N> for OrderedMap<N, E> {
    type Output = E;

    fn index(&self, node: &N) -> &E {
        match self {
            Self::Tree(nodes) => &nodes[node],
            Self::Persistent(nodes) => &nodes[node],
        }
    }
}

impl<N: Clone + Ord, E: Clone> Default for OrderedMap<N, E> {
    fn default() -> Self {
        Self::Tree(Rc::default())
    }
}

impl<N: Clone + Ord, E: Clone> OrderedMap<N, E> {
    /// Keep small adjacency lists in trees, but bound the cost of copying
    /// shared lists when backtracking over nodes with many neighbors.
    fn promote_if_large(&mut self) {
        if let Self::Tree(edges) = self
            && edges.len() >= 32
        {
            *self = Self::Persistent(edges.iter().map(|(k, v)| (k.clone(), v.clone())).collect());
        }
    }

    fn link(&mut self, key: N, backtracking: bool) -> &mut E
    where
        E: Default,
    {
        if backtracking {
            self.promote_if_large();
        }
        self.entry_or_default(key)
    }

    fn entry_or_default(&mut self, key: N) -> &mut E
    where
        E: Default,
    {
        match self {
            Self::Tree(edges) => Rc::make_mut(edges).entry(key).or_default(),
            Self::Persistent(edges) => edges.entry(key).or_default(),
        }
    }

    fn len(&self) -> usize {
        match self {
            Self::Tree(map) => map.len(),
            Self::Persistent(map) => map.len(),
        }
    }

    fn get<Q: Ord + ?Sized>(&self, key: &Q) -> Option<&E>
    where
        N: Borrow<Q>,
    {
        match self {
            Self::Tree(edges) => edges.get(key),
            Self::Persistent(edges) => edges.get(key),
        }
    }

    fn iter(&self) -> impl Iterator<Item = (&N, &E)> {
        match self {
            Self::Tree(edges) => itertools::Either::Left(edges.iter()),
            Self::Persistent(edges) => itertools::Either::Right(edges.iter()),
        }
    }

    fn keys(&self) -> impl Iterator<Item = &N> {
        self.iter().map(|(key, _)| key)
    }
}

impl<N: Eq + Ord + Clone, E: Default + Clone> Graph<N, E> {
    pub fn new() -> Graph<N, E> {
        Graph {
            nodes: OrderedMap::Persistent(im_rc::OrdMap::new()),
        }
    }

    /// Start with an unshared tree for resolution. Before backtracking,
    /// call `prepare_for_backtracking` so writes can share subtrees.
    pub(crate) fn for_resolve() -> Self {
        Self {
            nodes: OrderedMap::default(),
        }
    }

    /// Move the outer tree and large adjacency lists into persistent maps
    /// before either side of the first snapshot can modify them.
    pub(crate) fn prepare_for_backtracking(&mut self) {
        if let OrderedMap::Tree(nodes) = &mut self.nodes {
            let mut nodes = std::mem::take(Rc::make_mut(nodes));
            for edges in nodes.values_mut() {
                edges.promote_if_large();
            }
            self.nodes = OrderedMap::Persistent(nodes.into_iter().collect());
        }
    }

    pub fn add(&mut self, node: N) {
        self.nodes.entry_or_default(node);
    }

    pub fn link(&mut self, node: N, child: N) -> &mut E {
        let backtracking = matches!(self.nodes, OrderedMap::Persistent(_));
        self.nodes.entry_or_default(node).link(child, backtracking)
    }

    /// Like link, but the caller can finish updating the edge in place.
    /// This avoids a second lookup for persistent nodes and lets us
    /// insert a new node with its first edge already populated.
    pub(crate) fn update_edge(&mut self, node: N, child: N, update: impl FnOnce(&mut E)) {
        if let OrderedMap::Persistent(nodes) = &mut self.nodes {
            if let Some(edges) = nodes.get_mut(&node) {
                update(edges.link(child, true));
            } else {
                let mut edges = OrderedMap::default();
                update(edges.link(child, true));
                nodes.insert(node, edges);
            }
        } else {
            update(self.link(node, child));
        }
    }

    /// Add a node and link its children with a single lookup of the parent.
    /// On error, the node and all preceding links remain in the graph.
    pub(crate) fn try_add_edges<Err>(
        &mut self,
        node: N,
        children: impl IntoIterator<Item = Result<N, Err>>,
    ) -> Result<(), Err> {
        let backtracking = matches!(self.nodes, OrderedMap::Persistent(_));
        let edges = self.nodes.entry_or_default(node);
        for child in children {
            edges.link(child?, backtracking);
        }
        Ok(())
    }

    /// Returns the graph obtained by reversing all edges.
    pub fn reversed(&self) -> Graph<N, E> {
        let mut ret = Graph::new();

        for n in self.iter() {
            ret.add(n.clone());
            for (m, e) in self.edges(n) {
                *ret.link(m.clone(), n.clone()) = e.clone();
            }
        }

        ret
    }

    pub fn contains<Q: ?Sized>(&self, k: &Q) -> bool
    where
        N: Borrow<Q>,
        Q: Ord + Eq,
    {
        self.nodes.get(k).is_some()
    }

    pub fn edge(&self, from: &N, to: &N) -> Option<&E> {
        self.nodes.get(from)?.get(to)
    }

    pub fn edges(&self, from: &N) -> impl Iterator<Item = (&N, &E)> + use<'_, N, E> {
        self.nodes.get(from).into_iter().flat_map(|x| x.iter())
    }

    /// A topological sort of the `Graph`
    pub fn sort(&self) -> Vec<N> {
        let mut ret = Vec::new();
        let mut marks = BTreeSet::new();

        for node in self.nodes.keys() {
            self.sort_inner_visit(node, &mut ret, &mut marks);
        }

        ret
    }

    fn sort_inner_visit(&self, node: &N, dst: &mut Vec<N>, marks: &mut BTreeSet<N>) {
        if !marks.insert(node.clone()) {
            return;
        }

        for child in self.nodes[node].keys() {
            self.sort_inner_visit(child, dst, marks);
        }

        dst.push(node.clone());
    }

    pub fn iter(&self) -> impl Iterator<Item = &N> {
        self.nodes.keys()
    }

    /// Walk every node and its outgoing edges in order without looking up each node again.
    pub(crate) fn nodes_with_edges(
        &self,
    ) -> impl Iterator<Item = (&N, impl Iterator<Item = (&N, &E)>)> {
        self.nodes.iter().map(|(node, edges)| (node, edges.iter()))
    }

    pub fn len(&self) -> usize {
        self.nodes.len()
    }

    /// Checks if there is a path from `from` to `to`.
    pub fn is_path_from_to<'a>(&'a self, from: &'a N, to: &'a N) -> bool {
        let mut stack = vec![from];
        let mut seen = BTreeSet::new();
        seen.insert(from);
        while let Some(iter) = stack.pop().and_then(|p| self.nodes.get(p)) {
            for p in iter.keys() {
                if p == to {
                    return true;
                }
                if seen.insert(p) {
                    stack.push(p);
                }
            }
        }
        false
    }

    /// Resolves one of the paths from the given dependent package down to a leaf.
    ///
    /// The path return will be the shortest path, or more accurately one of the paths with the shortest length.
    ///
    /// Each element contains a node along with an edge except the first one.
    /// The representation would look like:
    ///
    /// (Node0,) -> (Node1, Edge01) -> (Node2, Edge12)...
    pub fn path_to_bottom<'a>(&'a self, pkg: &'a N) -> Vec<(&'a N, Option<&'a E>)> {
        self.path_to(pkg, |s, p| s.edges(p))
    }

    /// Resolves one of the paths from the given dependent package up to the root.
    ///
    /// The path return will be the shortest path, or more accurately one of the paths with the shortest length.
    ///
    /// Each element contains a node along with an edge except the first one.
    /// The representation would look like:
    ///
    /// (Node0,) -> (Node1, Edge01) -> (Node2, Edge12)...
    pub fn path_to_top<'a>(&'a self, pkg: &'a N) -> Vec<(&'a N, Option<&'a E>)> {
        self.path_to(pkg, |s, pk| {
            // Note that this implementation isn't the most robust per se, we'll
            // likely have to tweak this over time. For now though it works for what
            // it's used for!
            s.nodes
                .iter()
                .filter_map(|(p, adjacent)| adjacent.get(pk).map(|e| (p, e)))
        })
    }
}

impl<'s, N: Eq + Ord + Clone + 's, E: Default + Clone + 's> Graph<N, E> {
    fn path_to<'a, F, I>(&'s self, pkg: &'a N, fn_edge: F) -> Vec<(&'a N, Option<&'a E>)>
    where
        I: Iterator<Item = (&'a N, &'a E)>,
        F: Fn(&'s Self, &'a N) -> I,
        'a: 's,
    {
        let mut back_link = BTreeMap::new();
        let mut queue = VecDeque::from([pkg]);
        let mut last = pkg;

        while let Some(p) = queue.pop_front() {
            last = p;
            let mut out_edges = true;
            for (child, edge) in fn_edge(&self, p) {
                out_edges = false;
                back_link.entry(child).or_insert_with(|| {
                    queue.push_back(child);
                    (p, edge)
                });
            }
            if out_edges {
                break;
            }
        }

        let mut result = Vec::new();
        let mut next = last;
        while let Some((p, e)) = back_link.remove(&next) {
            result.push((next, Some(e)));
            next = p;
        }
        if result.iter().all(|(n, _)| n != &next) {
            result.push((next, None));
        }
        result.reverse();
        #[cfg(debug_assertions)]
        {
            for x in result.windows(2) {
                let [(n2, _), (n1, Some(e12))] = x else {
                    unreachable!()
                };
                assert!(std::ptr::eq(
                    self.edge(n1, n2).or(self.edge(n2, n1)).unwrap(),
                    *e12
                ));
            }
            let last = result.last().unwrap().0;
            let set: Vec<_> = result.iter().map(|(k, _)| k).collect();
            if !fn_edge(&self, last)
                .filter(|(e, _)| !set.contains(&e))
                .next()
                .is_none()
            {
                self.print_for_test();
                unreachable!("The last element in the path should not have outgoing edges");
            }
        }
        result
    }
}

#[test]
fn path_to_case() {
    let mut new = Graph::new();
    new.link(0, 3);
    new.link(1, 0);
    new.link(2, 0);
    new.link(2, 1);
    assert_eq!(
        new.path_to_bottom(&2),
        vec![(&2, None), (&0, Some(&())), (&3, Some(&()))]
    );
}

#[test]
fn path_to_self() {
    // Extracted from #12941
    let mut new: Graph<i32, ()> = Graph::new();
    new.link(0, 0);
    assert_eq!(new.path_to_bottom(&0), vec![(&0, Some(&()))]);
}

#[test]
fn backtracking_preserves_edges_and_order() {
    let mut initial = Graph::new();
    *initial.link(1, 3) = 1;
    *initial.link(1, 2) = 2;
    let mut alternate = initial.clone();
    *alternate.link(1, 2) = 3;
    *alternate.link(1, 4) = 4;
    assert_eq!(initial.edges(&1).collect::<Vec<_>>(), [(&2, &2), (&3, &1)]);
    assert_eq!(
        alternate.edges(&1).collect::<Vec<_>>(),
        [(&2, &3), (&3, &1), (&4, &4)]
    );
}

#[test]
fn preparing_for_backtracking_preserves_order_and_snapshots() {
    let mut graph = Graph::for_resolve();
    let mut reference = Graph::new();
    for g in [&mut graph, &mut reference] {
        g.add(0);
        for i in (1..=128).rev() {
            *g.link(i, 0) = i;
            *g.link(1, i) = i;
        }
    }
    let before = graph.clone();
    assert!(matches!(before.nodes, OrderedMap::Tree(_)));
    assert!(matches!(before.nodes[&1], OrderedMap::Tree(_)));
    graph.prepare_for_backtracking();
    let frame = graph.clone();
    graph.prepare_for_backtracking();
    assert!(matches!(frame.nodes, OrderedMap::Persistent(_)));
    for g in [&frame, &graph] {
        assert!(matches!(g.nodes[&1], OrderedMap::Persistent(_)));
        assert!(matches!(g.nodes[&2], OrderedMap::Tree(_)));
    }
    assert_eq!(before, reference);
    assert_eq!(frame, reference);
    assert!(
        graph
            .nodes_with_edges()
            .map(|(node, _)| node)
            .eq(reference.iter())
    );
    for (node, edges) in graph.nodes_with_edges() {
        assert!(edges.eq(reference.edges(node)));
    }
    graph.update_edge(1, 64, |v| *v += 1);
    graph.update_edge(129, 0, |v| *v = 129);
    assert_eq!(graph.edge(&1, &64), Some(&65));
    assert_eq!(graph.edge(&129, &0), Some(&129));
    assert_eq!(frame, reference);
    assert_eq!(before, reference);
}

#[test]
fn backtracking_over_large_fan_in() {
    let mut graph = Graph::new();
    let mut frames = Vec::new();
    for child in 1..=256 {
        frames.push(graph.clone());
        *graph.link(0, child) = child;
    }
    assert!(matches!(frames[32].nodes[&0], OrderedMap::Tree(_)));
    assert!(matches!(frames[33].nodes[&0], OrderedMap::Persistent(_)));
    let mut alternate = frames[33].clone();
    *alternate.link(0, 12) = 100;
    assert_eq!(alternate.edge(&0, &12), Some(&100));
    assert_eq!(frames[33].edge(&0, &12), Some(&12));
    for (count, frame) in frames.iter().enumerate() {
        assert!(frame.edges(&0).map(|(_, v)| *v).eq(1..=count));
    }
    let mut other = Graph::new();
    for child in (1..=256).rev() {
        *other.link(0, child) = child;
        *other.link(0, child) = child;
    }
    assert_eq!(graph, other);
}

#[test]
fn grouped_edges_preserve_order_and_stop_at_the_first_error() {
    let mut graph = Graph::<i32, i32>::new();
    graph
        .try_add_edges(1, std::iter::empty::<Result<_, ()>>())
        .unwrap();
    *graph.link(0, 2) = 7;
    let children = (1..=40).rev().map(Ok).chain([Err("invalid"), Ok(41)]);
    assert_eq!(graph.try_add_edges(0, children), Err("invalid"));
    assert!(graph.iter().copied().eq([0, 1]));
    assert!(graph.edges(&0).map(|(&child, _)| child).eq(1..=40));
    assert_eq!(graph.edge(&0, &2), Some(&7));
}

#[test]
fn completed_graph_preserves_order_and_snapshot() {
    let mut completed = Graph::for_resolve();
    let mut persistent = Graph::new();
    for graph in [&mut completed, &mut persistent] {
        for i in (1..=64).rev() {
            graph.add(i);
            *graph.link(0, i) = i;
        }
        *graph.link(0, 1) = 42;
        let children = (2..=48).rev().map(Ok).chain([Err("invalid"), Ok(49)]);
        assert_eq!(graph.try_add_edges(1, children), Err("invalid"));
    }
    for node in [0, 1] {
        assert!(matches!(completed.nodes[&node], OrderedMap::Tree(_)));
        assert!(matches!(persistent.nodes[&node], OrderedMap::Persistent(_)));
    }
    assert!(completed.edges(&1).map(|(&child, _)| child).eq(2..=48));
    assert_eq!(completed, persistent);
    assert!(completed.iter().copied().eq(0..=64));
    assert_eq!(completed.sort(), persistent.sort());
    assert_eq!(completed.path_to_top(&2), persistent.path_to_top(&2));
    assert!(completed.contains(&64));
    assert_eq!(completed.len(), 65);
    let snapshot = completed.clone();
    *completed.link(0, 1) = 7;
    assert_eq!(snapshot.edge(&0, &1), Some(&42));
    assert_eq!(snapshot, persistent);
    assert_ne!(completed, snapshot);
}

#[test]
fn updating_edges_preserves_shared_nodes() {
    for mut graph in [Graph::new(), Graph::for_resolve()] {
        let mut reference = Graph::new();
        for i in 0..128 {
            graph.update_edge(i, 0, |edge| *edge = i);
            *reference.link(i, 0) = i;
        }
        let snapshot = graph.clone();
        graph.update_edge(128, 0, |edge| *edge = 128);
        graph.update_edge(64, 1, |edge| *edge = 1);
        graph.update_edge(64, 0, |edge| *edge += 1);
        assert_eq!(snapshot, reference);
        *reference.link(128, 0) = 128;
        *reference.link(64, 1) = 1;
        *reference.link(64, 0) += 1;
        assert_eq!(graph, reference);
    }
}

#[test]
fn reverse() {
    let mut new: Graph<i32, ()> = Graph::new();
    new.link(0, 1);
    new.link(0, 2);

    let mut expected: Graph<i32, ()> = Graph::new();
    expected.add(0);
    expected.link(1, 0);
    expected.link(2, 0);
    assert_eq!(new.reversed(), expected);
}

impl<N: Eq + Ord + Clone, E: Default + Clone> Default for Graph<N, E> {
    fn default() -> Graph<N, E> {
        Graph::new()
    }
}

impl<N: fmt::Display + Eq + Ord + Clone, E: Clone> fmt::Debug for Graph<N, E> {
    fn fmt(&self, fmt: &mut fmt::Formatter<'_>) -> fmt::Result {
        writeln!(fmt, "Graph {{")?;

        for (n, e) in self.nodes.iter() {
            writeln!(fmt, "  - {}", n)?;

            for n in e.keys() {
                writeln!(fmt, "    - {}", n)?;
            }
        }

        write!(fmt, "}}")?;

        Ok(())
    }
}

impl<N: Eq + Ord + Clone, E: Clone> Graph<N, E> {
    /// Prints the graph for constructing unit tests.
    ///
    /// For purposes of graph traversal algorithms the edge values do not matter,
    /// and the only value of the node we care about is the order it gets compared in.
    /// This constructs a graph with the same topology but with integer keys and unit edges.
    #[cfg(debug_assertions)]
    #[allow(clippy::print_stderr)]
    fn print_for_test(&self) {
        // Isolate and print a test case.
        let names = self
            .nodes
            .keys()
            .chain(self.nodes.iter().flat_map(|(_, vs)| vs.keys()))
            .collect::<BTreeSet<_>>()
            .into_iter()
            .collect::<Vec<_>>();
        let mut new = Graph::new();
        for n1 in self.nodes.keys() {
            let name1 = names.binary_search(&n1).unwrap();
            new.add(name1);
            for n2 in self.nodes[n1].keys() {
                let name2 = names.binary_search(&n2).unwrap();
                *new.link(name1, name2) = ();
            }
        }
        eprintln!("Graph for tests = {new:#?}");
    }
}

impl<N: Eq + Ord + Clone, E: Eq + Clone> PartialEq for Graph<N, E> {
    fn eq(&self, other: &Graph<N, E>) -> bool {
        match (&self.nodes, &other.nodes) {
            (OrderedMap::Persistent(a), OrderedMap::Persistent(b)) => a == b,
            _ => self.nodes == other.nodes,
        }
    }
}
impl<N: Eq + Ord + Clone, E: Eq + Clone> Eq for Graph<N, E> {}

impl<N: Eq + Ord + Clone, E: Clone> Clone for Graph<N, E> {
    fn clone(&self) -> Graph<N, E> {
        Graph {
            nodes: self.nodes.clone(),
        }
    }
}

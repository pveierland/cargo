//! A versioned directory graph with ordinary storage objects. Keep a flat
//! inventory of distinct digests for GC and transport. Only the nodes carry
//! names, modes, sizes and edges. No provider chooses a path or an offset.
use super::*;

const FANOUT: usize = 256;

type Entries = Vec<(String, Child)>;

#[derive(Serialize, Deserialize)]
#[serde(rename_all = "kebab-case", deny_unknown_fields)]
enum Node {
    Directory(u32, Entries),
    Paged(u32, Vec<ContentHash>),
    Page(Entries),
}

#[derive(Serialize, Deserialize)]
#[serde(rename_all = "kebab-case", deny_unknown_fields)]
enum Child {
    Directory(ContentHash),
    File(StoredFile, u64),
    Link(String),
}

impl Manifest {
    /// Build from the leaves up. Using the same encoder for preview and
    /// readback also checks page boundaries, ordering and canonical JSON.
    pub(super) fn directory_graph(&self, store: Option<&Store>) -> CargoResult<Self> {
        let tree = self.validate()?;
        ensure!(
            !tree.directories.is_empty(),
            "directory objects require a directory"
        );
        let mut nodes = BTreeMap::new();
        let mut budget = store::MAX_MANIFEST;
        let mut encode = |node| -> CargoResult<ContentHash> {
            let bytes = serde_json::to_vec(&node)?;
            let id = ContentHash::of_bytes(&bytes);
            if nodes.insert(id, bytes.len() as u64).is_none() {
                budget = budget
                    .checked_sub(bytes.len() as u64)
                    .context("directory objects too large")?;
                if let Some(store) = store {
                    store.store_buffer(id, &bytes)?;
                }
            }
            Ok(id)
        };
        let mut children = BTreeMap::<&Path, BTreeMap<String, Child>>::new();
        let split = |path: &Path| {
            tree::encode(Path::new(
                path.file_name().context("missing directory entry")?,
            ))
        };
        for (path, (file, size)) in &tree.files {
            children
                .entry(path.parent().unwrap())
                .or_default()
                .insert(split(path)?, Child::File((*file).clone(), *size));
        }
        for (path, target) in &tree.links {
            children
                .entry(path.parent().unwrap())
                .or_default()
                .insert(split(path)?, Child::Link(tree::encode(target)?));
        }
        let mut root = None;
        for (path, &mode) in tree.directories.iter().rev() {
            let entries = children
                .remove(path.as_path())
                .unwrap_or_default()
                .into_iter();
            let id = if entries.len() <= FANOUT {
                encode(Node::Directory(mode, entries.collect()))?
            } else {
                let mut pages = Vec::new();
                let mut entries = entries;
                while entries.len() != 0 {
                    pages.push(encode(Node::Page(entries.by_ref().take(FANOUT).collect()))?);
                }
                ensure!(pages.len() <= FANOUT, "directory fanout exceeded");
                encode(Node::Paged(mode, pages))?
            };
            if let Some(parent) = path.parent() {
                children
                    .entry(parent)
                    .or_default()
                    .insert(split(path)?, Child::Directory(id));
            } else {
                root = Some(id);
            }
        }
        let mut graph = Self {
            schema: Schema::Directory {
                root: root.context("missing directory root")?,
                nodes: nodes.len(),
            },
            ..Self::default()
        };
        // Six ASCII digits in hex preserve order through ordinary tree
        // validation. The inventory is never mounted or handed to a build.
        graph.directories.insert(String::new(), 0o555);
        for (&hash, &size) in nodes.iter().chain(&self.sizes) {
            if graph.sizes.insert(hash, size).is_none() {
                let name = hex::encode(format!("{:06}", graph.files.len()));
                graph.files.insert(
                    name,
                    StoredFile {
                        hash,
                        mode: Some(0o444),
                    },
                );
            }
        }
        graph.validate()?;
        graph.id()?;
        Ok(graph)
    }

    pub(super) fn expand(
        self,
        store: &Store,
        reader: &mut tier::SnapshotReader<'_>,
    ) -> CargoResult<Self> {
        let Schema::Directory { root, nodes } = self.schema else {
            return Ok(self);
        };
        self.validate()?;
        ensure!(
            nodes > 0 && nodes <= self.files.len(),
            "invalid directory object count"
        );
        let required = self
            .files
            .values()
            .take(nodes)
            .map(|file| (file.hash, self.sizes[&file.hash]))
            .collect::<BTreeMap<_, _>>();
        ensure!(
            required.len() == nodes && required.values().sum::<u64>() <= store::MAX_MANIFEST,
            "invalid directory inventory"
        );
        let work = reader.prepare(&self, &required)?;
        // A directory may occur at many names. Read one verified copy
        // per digest while bounding both resident and expanded metadata.
        let mut objects = BTreeMap::new();
        for (hash, size) in required {
            let bytes = store
                .read_object(hash, size)
                .context("invalid directory object")?;
            ensure!(bytes.len() as u64 == size, "invalid directory object size");
            objects.insert(hash, bytes);
        }
        let mut remaining = store::MAX_MANIFEST * 2;
        let mut read = |hash: ContentHash| -> CargoResult<Node> {
            let bytes = objects.get(&hash).context("unlisted directory object")?;
            remaining = remaining
                .checked_sub(bytes.len() as u64)
                .context("oversized directory expansion")?;
            Ok(serde_json::from_slice(bytes)?)
        };
        let mut flat = Manifest::default();
        let mut stack = vec![(PathBuf::new(), root, 0)];
        let mut names_left = store::MAX_MANIFEST as usize;
        while let Some((path, id, depth)) = stack.pop() {
            ensure!(depth <= MAX_DEPTH, "directory graph too deep");
            let (mode, pages) = match read(id)? {
                Node::Directory(mode, entries) => (mode, vec![entries]),
                Node::Paged(mode, parts) => {
                    ensure!(parts.len() <= FANOUT, "invalid directory page count");
                    let mut pages = Vec::new();
                    for part in parts {
                        let Node::Page(entries) = read(part)? else {
                            bail!("invalid directory page");
                        };
                        ensure!(entries.len() <= FANOUT, "oversized directory page");
                        pages.push(entries);
                    }
                    (mode, pages)
                }
                Node::Page(_) => bail!("expected directory"),
            };
            let name = tree::encode(&path)?;
            ensure!(
                flat.directories.insert(name, mode).is_none(),
                "duplicate virtual directory"
            );
            for entries in pages {
                ensure!(entries.len() <= FANOUT, "directory fanout exceeded");
                for (name, entry) in entries {
                    ensure!(
                        flat.len() + stack.len() < MAX_ENTRIES && depth < MAX_DEPTH,
                        "oversized directory graph"
                    );
                    let part = tree::decode(&name)?;
                    ensure!(
                        part.components().count() == 1,
                        "invalid directory component"
                    );
                    let child = path.join(part);
                    let name = tree::encode(&child)?;
                    names_left = names_left
                        .checked_sub(name.len())
                        .context("directory names too large")?;
                    match entry {
                        Child::Directory(id) => stack.push((child, id, depth + 1)),
                        Child::File(file, size) => {
                            flat.sizes.insert(file.hash, size);
                            ensure!(
                                flat.files.insert(name, file).is_none(),
                                "duplicate virtual file"
                            );
                        }
                        Child::Link(target) => {
                            names_left = names_left
                                .checked_sub(target.len())
                                .context("directory names too large")?;
                            ensure!(
                                flat.links.insert(name, target).is_none(),
                                "duplicate virtual link"
                            );
                        }
                    }
                }
            }
        }
        let rebuilt = flat.directory_graph(None)?;
        ensure!(rebuilt.id()? == self.id()?, "noncanonical directory graph");
        flat.id()?;
        flat.transport = Some(Box::new(self));
        flat.metadata_work = work;
        Ok(flat)
    }
}

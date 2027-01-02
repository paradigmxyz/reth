use crate::{
    utils::{extend_sorted_vec, kway_merge_disjoint_sorted, kway_merge_sorted},
    BranchNodeCompact, HashBuilder, Nibbles,
};
use alloc::{
    collections::{btree_map::BTreeMap, btree_set::BTreeSet},
    vec::Vec,
};
use alloy_primitives::{
    map::{B256Map, Entry, HashMap, HashSet},
    FixedBytes, B256,
};

/// The aggregation of trie updates.
#[derive(PartialEq, Eq, Clone, Default, Debug)]
#[cfg_attr(any(test, feature = "serde"), derive(serde::Serialize, serde::Deserialize))]
pub struct TrieUpdates {
    /// Collection of updated intermediate account nodes indexed by full path.
    #[cfg_attr(any(test, feature = "serde"), serde(with = "serde_nibbles_map"))]
    pub account_nodes: HashMap<Nibbles, BranchNodeCompact>,
    /// Collection of removed intermediate account nodes indexed by full path.
    #[cfg_attr(any(test, feature = "serde"), serde(with = "serde_nibbles_set"))]
    pub removed_nodes: HashSet<Nibbles>,
    /// Collection of updated storage tries indexed by the hashed address.
    pub storage_tries: B256Map<StorageTrieUpdates>,
}

impl TrieUpdates {
    /// Creates a new `TrieUpdates` with pre-allocated capacity.
    pub fn with_capacity(account_nodes: usize, storage_tries: usize) -> Self {
        Self {
            account_nodes: HashMap::with_capacity_and_hasher(account_nodes, Default::default()),
            removed_nodes: HashSet::with_capacity_and_hasher(account_nodes / 4, Default::default()),
            storage_tries: B256Map::with_capacity_and_hasher(storage_tries, Default::default()),
        }
    }

    /// Returns `true` if the updates are empty.
    pub fn is_empty(&self) -> bool {
        self.account_nodes.is_empty() &&
            self.removed_nodes.is_empty() &&
            self.storage_tries.is_empty()
    }

    /// Returns reference to updated account nodes.
    pub const fn account_nodes_ref(&self) -> &HashMap<Nibbles, BranchNodeCompact> {
        &self.account_nodes
    }

    /// Returns a reference to removed account nodes.
    pub const fn removed_nodes_ref(&self) -> &HashSet<Nibbles> {
        &self.removed_nodes
    }

    /// Returns a reference to updated storage tries.
    pub const fn storage_tries_ref(&self) -> &B256Map<StorageTrieUpdates> {
        &self.storage_tries
    }

    /// Extends the trie updates.
    pub fn extend(&mut self, mut other: Self) {
        self.extend_common(&other);
        if self.account_nodes.is_empty() {
            other.account_nodes.remove(&Nibbles::default());
            self.account_nodes = other.account_nodes;
        } else if !other.account_nodes.is_empty() {
            self.account_nodes.reserve(other.account_nodes.len());
            self.account_nodes.extend(exclude_empty_from_pair(other.account_nodes));
        }
        if self.removed_nodes.is_empty() {
            other.removed_nodes.remove(&Nibbles::default());
            self.removed_nodes = other.removed_nodes;
        } else if !other.removed_nodes.is_empty() {
            self.removed_nodes.reserve(other.removed_nodes.len());
            self.removed_nodes.extend(exclude_empty(other.removed_nodes));
        }
        if !other.storage_tries.is_empty() {
            self.storage_tries.reserve(other.storage_tries.len());
            for (hashed_address, mut storage_trie) in other.storage_tries {
                match self.storage_tries.entry(hashed_address) {
                    Entry::Occupied(mut entry) => entry.get_mut().extend(storage_trie),
                    Entry::Vacant(entry) => {
                        storage_trie.storage_nodes.remove(&Nibbles::default());
                        storage_trie.removed_nodes.remove(&Nibbles::default());
                        entry.insert(storage_trie);
                    }
                }
            }
        }
    }

    /// Extends the trie updates.
    ///
    /// Slightly less efficient than [`Self::extend`], but preferred to `extend(other.clone())`.
    pub fn extend_ref(&mut self, other: &Self) {
        self.extend_common(other);
        if !other.account_nodes.is_empty() {
            self.account_nodes.reserve(other.account_nodes.len());
            self.account_nodes.extend(exclude_empty_from_pair(
                other.account_nodes.iter().map(|(k, v)| (*k, v.clone())),
            ));
        }
        if !other.removed_nodes.is_empty() {
            self.removed_nodes.reserve(other.removed_nodes.len());
            self.removed_nodes.extend(exclude_empty(other.removed_nodes.iter().copied()));
        }
        if !other.storage_tries.is_empty() {
            self.storage_tries.reserve(other.storage_tries.len());
            for (hashed_address, storage_trie) in &other.storage_tries {
                self.storage_tries.entry(*hashed_address).or_default().extend_ref(storage_trie);
            }
        }
    }

    fn extend_common(&mut self, other: &Self) {
        if other.removed_nodes.is_empty() || self.account_nodes.is_empty() {
            return;
        }
        if other.removed_nodes.len() < self.account_nodes.len() {
            for nibbles in &other.removed_nodes {
                self.account_nodes.remove(nibbles);
            }
        } else {
            self.account_nodes.retain(|nibbles, _| !other.removed_nodes.contains(nibbles));
        }
    }

    /// Extend trie updates with sorted data, converting directly into the unsorted `HashMap`
    /// representation. This is more efficient than first converting to `TrieUpdates` and
    /// then extending, as it avoids creating intermediate `HashMap` allocations.
    ///
    /// This top-level helper merges account nodes and delegates each account's storage trie to
    /// [`StorageTrieUpdates::extend_from_sorted`].
    pub fn extend_from_sorted(&mut self, sorted: &TrieUpdatesSorted) {
        // Reserve capacity for account nodes
        let new_nodes_count = sorted.account_nodes.len();
        self.account_nodes.reserve(new_nodes_count);

        // Insert account nodes from sorted (only non-None entries)
        for (nibbles, maybe_node) in &sorted.account_nodes {
            if nibbles.is_empty() {
                continue;
            }
            match maybe_node {
                Some(node) => {
                    self.removed_nodes.remove(nibbles);
                    self.account_nodes.insert(*nibbles, node.clone());
                }
                None => {
                    self.account_nodes.remove(nibbles);
                    self.removed_nodes.insert(*nibbles);
                }
            }
        }

        // Extend storage tries
        self.storage_tries.reserve(sorted.storage_tries.len());
        for (hashed_address, sorted_storage) in &sorted.storage_tries {
            self.storage_tries
                .entry(*hashed_address)
                .or_default()
                .extend_from_sorted(sorted_storage);
        }
    }

    /// Insert storage updates for a given hashed address.
    pub fn insert_storage_updates(
        &mut self,
        hashed_address: B256,
        storage_updates: StorageTrieUpdates,
    ) {
        if storage_updates.is_empty() {
            return;
        }
        let existing = self.storage_tries.insert(hashed_address, storage_updates);
        debug_assert!(existing.is_none());
    }

    /// Finalize state trie updates.
    pub fn finalize(
        &mut self,
        hash_builder: HashBuilder,
        removed_keys: HashSet<Nibbles>,
        destroyed_storage_trie_nodes: B256Map<Vec<Nibbles>>,
    ) {
        // Retrieve updated nodes from hash builder.
        let (_, updated_nodes) = hash_builder.split();
        self.account_nodes.extend(exclude_empty_from_pair(updated_nodes));

        // Add deleted node paths.
        self.removed_nodes.extend(exclude_empty(removed_keys));

        // Add removed storage trie nodes for destroyed accounts.
        for (hashed_address, removed_nodes) in destroyed_storage_trie_nodes {
            let storage_updates = self.storage_tries.entry(hashed_address).or_default();
            storage_updates.removed_nodes.extend(removed_nodes);
        }
    }

    /// Converts trie updates into [`TrieUpdatesSorted`].
    pub fn into_sorted(mut self) -> TrieUpdatesSorted {
        let mut account_nodes =
            Vec::with_capacity(self.account_nodes.len() + self.removed_nodes.len());
        if self.removed_nodes.is_empty() {
            account_nodes
                .extend(self.account_nodes.into_iter().map(|(path, node)| (path, Some(node))));
        } else if self.removed_nodes.len() <= self.account_nodes.len() {
            // Updated nodes take precedence over removed nodes.
            for path in self.removed_nodes {
                if !self.account_nodes.contains_key(&path) {
                    account_nodes.push((path, None));
                }
            }
            account_nodes
                .extend(self.account_nodes.into_iter().map(|(path, node)| (path, Some(node))));
        } else {
            for (path, node) in self.account_nodes {
                self.removed_nodes.remove(&path);
                account_nodes.push((path, Some(node)));
            }
            account_nodes.extend(self.removed_nodes.into_iter().map(|path| (path, None)));
        }
        account_nodes.sort_unstable_by_key(|a| a.0);

        let mut storage_tries =
            B256Map::with_capacity_and_hasher(self.storage_tries.len(), Default::default());
        for (hashed_address, updates) in self.storage_tries {
            storage_tries.insert(hashed_address, updates.into_sorted());
        }
        TrieUpdatesSorted { account_nodes, storage_tries }
    }

    /// Creates a sorted copy without consuming self.
    /// More efficient than `.clone().into_sorted()` as it avoids cloning `HashMap` metadata.
    pub fn clone_into_sorted(&self) -> TrieUpdatesSorted {
        let mut account_nodes =
            Vec::with_capacity(self.account_nodes.len() + self.removed_nodes.len());
        account_nodes
            .extend(self.account_nodes.iter().map(|(path, node)| (*path, Some(node.clone()))));

        // Add removed nodes that aren't already updated (updated nodes take precedence)
        if !self.removed_nodes.is_empty() {
            account_nodes.extend(
                self.removed_nodes
                    .iter()
                    .filter(|path| !self.account_nodes.contains_key(*path))
                    .map(|path| (*path, None)),
            );
        }
        account_nodes.sort_unstable_by_key(|a| a.0);

        let mut storage_tries =
            B256Map::with_capacity_and_hasher(self.storage_tries.len(), Default::default());
        for (&hashed_address, updates) in &self.storage_tries {
            storage_tries.insert(hashed_address, updates.clone_into_sorted());
        }
        TrieUpdatesSorted { account_nodes, storage_tries }
    }

    /// Allocates sorted collections borrowing the trie updates as [`TrieUpdatesSortedRef`].
    pub fn to_sorted_ref(&self) -> TrieUpdatesSortedRef<'_> {
        let mut account_nodes = self.account_nodes.iter().collect::<Vec<_>>();
        account_nodes.sort_unstable_by(|a, b| a.0.cmp(b.0));

        TrieUpdatesSortedRef {
            removed_nodes: self.removed_nodes.iter().collect::<BTreeSet<_>>(),
            account_nodes,
            storage_tries: self.storage_tries.iter().map(|m| (*m.0, m.1.to_sorted_ref())).collect(),
        }
    }

    /// Clears the nodes and storage trie maps in this `TrieUpdates`.
    pub fn clear(&mut self) {
        self.account_nodes.clear();
        self.removed_nodes.clear();
        self.storage_tries.clear();
    }
}

/// Trie updates for storage trie of a single account.
#[derive(PartialEq, Eq, Clone, Default, Debug)]
#[cfg_attr(any(test, feature = "serde"), derive(serde::Serialize, serde::Deserialize))]
pub struct StorageTrieUpdates {
    /// Collection of updated storage trie nodes.
    #[cfg_attr(any(test, feature = "serde"), serde(with = "serde_nibbles_map"))]
    pub storage_nodes: HashMap<Nibbles, BranchNodeCompact>,
    /// Collection of removed storage trie nodes.
    #[cfg_attr(any(test, feature = "serde"), serde(with = "serde_nibbles_set"))]
    pub removed_nodes: HashSet<Nibbles>,
}

#[cfg(feature = "test-utils")]
impl StorageTrieUpdates {
    /// Creates storage trie updates from the provided nodes.
    pub fn new(updates: impl IntoIterator<Item = (Nibbles, BranchNodeCompact)>) -> Self {
        Self { storage_nodes: exclude_empty_from_pair(updates).collect(), ..Default::default() }
    }
}

impl StorageTrieUpdates {
    /// Returns the length of updated nodes.
    pub fn len(&self) -> usize {
        self.storage_nodes.len() + self.removed_nodes.len()
    }

    /// Returns reference to updated storage nodes.
    pub const fn storage_nodes_ref(&self) -> &HashMap<Nibbles, BranchNodeCompact> {
        &self.storage_nodes
    }

    /// Returns reference to removed storage nodes.
    pub const fn removed_nodes_ref(&self) -> &HashSet<Nibbles> {
        &self.removed_nodes
    }

    /// Returns `true` if storage updates are empty.
    pub fn is_empty(&self) -> bool {
        self.storage_nodes.is_empty() && self.removed_nodes.is_empty()
    }

    /// Extends storage trie updates.
    pub fn extend(&mut self, mut other: Self) {
        self.extend_common(&other);
        if self.storage_nodes.is_empty() {
            other.storage_nodes.remove(&Nibbles::default());
            self.storage_nodes = other.storage_nodes;
        } else if !other.storage_nodes.is_empty() {
            self.storage_nodes.reserve(other.storage_nodes.len());
            self.storage_nodes.extend(exclude_empty_from_pair(other.storage_nodes));
        }
        if self.removed_nodes.is_empty() {
            other.removed_nodes.remove(&Nibbles::default());
            self.removed_nodes = other.removed_nodes;
        } else if !other.removed_nodes.is_empty() {
            self.removed_nodes.reserve(other.removed_nodes.len());
            self.removed_nodes.extend(exclude_empty(other.removed_nodes));
        }
    }

    /// Extends storage trie updates.
    ///
    /// Slightly less efficient than [`Self::extend`], but preferred to `extend(other.clone())`.
    pub fn extend_ref(&mut self, other: &Self) {
        self.extend_common(other);
        if !other.storage_nodes.is_empty() {
            self.storage_nodes.reserve(other.storage_nodes.len());
            self.storage_nodes.extend(exclude_empty_from_pair(
                other.storage_nodes.iter().map(|(k, v)| (*k, v.clone())),
            ));
        }
        if !other.removed_nodes.is_empty() {
            self.removed_nodes.reserve(other.removed_nodes.len());
            self.removed_nodes.extend(exclude_empty(other.removed_nodes.iter().copied()));
        }
    }

    fn extend_common(&mut self, other: &Self) {
        if other.removed_nodes.is_empty() || self.storage_nodes.is_empty() {
            return;
        }
        if other.removed_nodes.len() < self.storage_nodes.len() {
            for nibbles in &other.removed_nodes {
                self.storage_nodes.remove(nibbles);
            }
        } else {
            self.storage_nodes.retain(|nibbles, _| !other.removed_nodes.contains(nibbles));
        }
    }

    /// Extend storage trie updates with sorted data, converting directly into the unsorted
    /// `HashMap` representation. This is more efficient than first converting to
    /// `StorageTrieUpdates` and then extending, as it avoids creating intermediate `HashMap`
    /// allocations.
    ///
    /// This is invoked from [`TrieUpdates::extend_from_sorted`] for each account.
    pub fn extend_from_sorted(&mut self, sorted: &StorageTrieUpdatesSorted) {
        // Reserve capacity for storage nodes
        let new_nodes_count = sorted.storage_nodes.len();
        self.storage_nodes.reserve(new_nodes_count);

        // Remove nodes marked as removed and insert new nodes
        for (nibbles, maybe_node) in &sorted.storage_nodes {
            if nibbles.is_empty() {
                continue;
            }
            if let Some(node) = maybe_node {
                self.removed_nodes.remove(nibbles);
                self.storage_nodes.insert(*nibbles, node.clone());
            } else {
                self.storage_nodes.remove(nibbles);
                self.removed_nodes.insert(*nibbles);
            }
        }
    }

    /// Finalize storage trie updates for by taking updates from walker and hash builder.
    pub fn finalize(&mut self, hash_builder: HashBuilder, removed_keys: HashSet<Nibbles>) {
        // Retrieve updated nodes from hash builder.
        let (_, updated_nodes) = hash_builder.split();
        self.storage_nodes.extend(exclude_empty_from_pair(updated_nodes));

        // Add deleted node paths.
        self.removed_nodes.extend(exclude_empty(removed_keys));
    }

    /// Convert storage trie updates into [`StorageTrieUpdatesSorted`].
    pub fn into_sorted(mut self) -> StorageTrieUpdatesSorted {
        let mut storage_nodes =
            Vec::with_capacity(self.storage_nodes.len() + self.removed_nodes.len());
        if self.removed_nodes.is_empty() {
            storage_nodes
                .extend(self.storage_nodes.into_iter().map(|(path, node)| (path, Some(node))));
        } else if self.removed_nodes.len() <= self.storage_nodes.len() {
            // Updated nodes take precedence over removed nodes.
            for path in self.removed_nodes {
                if !self.storage_nodes.contains_key(&path) {
                    storage_nodes.push((path, None));
                }
            }
            storage_nodes
                .extend(self.storage_nodes.into_iter().map(|(path, node)| (path, Some(node))));
        } else {
            for (path, node) in self.storage_nodes {
                self.removed_nodes.remove(&path);
                storage_nodes.push((path, Some(node)));
            }
            storage_nodes.extend(self.removed_nodes.into_iter().map(|path| (path, None)));
        }
        storage_nodes.sort_unstable_by_key(|a| a.0);

        StorageTrieUpdatesSorted { storage_nodes }
    }

    /// Creates a sorted copy without consuming self.
    /// More efficient than `.clone().into_sorted()` as it avoids cloning `HashMap` metadata.
    pub fn clone_into_sorted(&self) -> StorageTrieUpdatesSorted {
        let mut storage_nodes =
            Vec::with_capacity(self.storage_nodes.len() + self.removed_nodes.len());
        storage_nodes
            .extend(self.storage_nodes.iter().map(|(path, node)| (*path, Some(node.clone()))));

        // Add removed nodes that aren't already updated (updated nodes take precedence)
        if !self.removed_nodes.is_empty() {
            storage_nodes.extend(
                self.removed_nodes
                    .iter()
                    .filter(|path| !self.storage_nodes.contains_key(*path))
                    .map(|path| (*path, None)),
            );
        }
        storage_nodes.sort_unstable_by_key(|a| a.0);

        StorageTrieUpdatesSorted { storage_nodes }
    }

    /// Allocates sorted collections borrowing the storage updates as
    /// [`StorageTrieUpdatesSortedRef`].
    pub fn to_sorted_ref(&self) -> StorageTrieUpdatesSortedRef<'_> {
        StorageTrieUpdatesSortedRef {
            removed_nodes: self.removed_nodes.iter().collect::<BTreeSet<_>>(),
            storage_nodes: self.storage_nodes.iter().collect::<BTreeMap<_, _>>(),
        }
    }
}

/// Serializes and deserializes any [`HashSet`] that includes [`Nibbles`] elements, by using the
/// hex-encoded packed representation.
///
/// This also sorts the set before serializing.
#[cfg(any(test, feature = "serde"))]
mod serde_nibbles_set {
    use crate::Nibbles;
    use alloc::{
        string::{String, ToString},
        vec::Vec,
    };
    use alloy_primitives::map::HashSet;
    use serde::{de::Error, Deserialize, Deserializer, Serialize, Serializer};

    pub(super) fn serialize<S>(map: &HashSet<Nibbles>, serializer: S) -> Result<S::Ok, S::Error>
    where
        S: Serializer,
    {
        let mut storage_nodes =
            map.iter().map(|elem| alloy_primitives::hex::encode(elem.pack())).collect::<Vec<_>>();
        storage_nodes.sort_unstable();
        storage_nodes.serialize(serializer)
    }

    pub(super) fn deserialize<'de, D>(deserializer: D) -> Result<HashSet<Nibbles>, D::Error>
    where
        D: Deserializer<'de>,
    {
        Vec::<String>::deserialize(deserializer)?
            .into_iter()
            .map(|node| {
                Ok(Nibbles::unpack(
                    alloy_primitives::hex::decode(node)
                        .map_err(|err| D::Error::custom(err.to_string()))?,
                ))
            })
            .collect::<Result<HashSet<_>, _>>()
    }
}

/// Serializes and deserializes any [`HashMap`] that uses [`Nibbles`] as keys, by using the
/// hex-encoded packed representation.
///
/// This also sorts the map's keys before encoding and serializing.
#[cfg(any(test, feature = "serde"))]
mod serde_nibbles_map {
    use crate::Nibbles;
    use alloc::{
        string::{String, ToString},
        vec::Vec,
    };
    use alloy_primitives::{hex, map::HashMap};
    use core::marker::PhantomData;
    use serde::{
        de::{Error, MapAccess, Visitor},
        ser::SerializeMap,
        Deserialize, Deserializer, Serialize, Serializer,
    };

    pub(super) fn serialize<S, T>(
        map: &HashMap<Nibbles, T>,
        serializer: S,
    ) -> Result<S::Ok, S::Error>
    where
        S: Serializer,
        T: Serialize,
    {
        let mut map_serializer = serializer.serialize_map(Some(map.len()))?;
        let mut storage_nodes = Vec::from_iter(map);
        storage_nodes.sort_unstable_by_key(|node| node.0);
        for (k, v) in storage_nodes {
            // pack, then hex encode the Nibbles
            let packed = alloy_primitives::hex::encode(k.pack());
            map_serializer.serialize_entry(&packed, &v)?;
        }
        map_serializer.end()
    }

    pub(super) fn deserialize<'de, D, T>(deserializer: D) -> Result<HashMap<Nibbles, T>, D::Error>
    where
        D: Deserializer<'de>,
        T: Deserialize<'de>,
    {
        struct NibblesMapVisitor<T> {
            marker: PhantomData<T>,
        }

        impl<'de, T> Visitor<'de> for NibblesMapVisitor<T>
        where
            T: Deserialize<'de>,
        {
            type Value = HashMap<Nibbles, T>;

            fn expecting(&self, formatter: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
                formatter.write_str("a map with hex-encoded Nibbles keys")
            }

            fn visit_map<A>(self, mut map: A) -> Result<Self::Value, A::Error>
            where
                A: MapAccess<'de>,
            {
                let mut result = HashMap::with_capacity_and_hasher(
                    map.size_hint().unwrap_or(0),
                    Default::default(),
                );

                while let Some((key, value)) = map.next_entry::<String, T>()? {
                    let decoded_key =
                        hex::decode(&key).map_err(|err| Error::custom(err.to_string()))?;

                    let nibbles = Nibbles::unpack(&decoded_key);

                    result.insert(nibbles, value);
                }

                Ok(result)
            }
        }

        deserializer.deserialize_map(NibblesMapVisitor { marker: PhantomData })
    }
}

/// Sorted trie updates reference used for serializing trie to file.
#[derive(PartialEq, Eq, Clone, Default, Debug)]
#[cfg_attr(any(test, feature = "serde"), derive(serde::Serialize))]
pub struct TrieUpdatesSortedRef<'a> {
    /// Sorted collection of updated state nodes with corresponding paths.
    pub account_nodes: Vec<(&'a Nibbles, &'a BranchNodeCompact)>,
    /// The set of removed state node keys.
    pub removed_nodes: BTreeSet<&'a Nibbles>,
    /// Storage tries stored by hashed address of the account the trie belongs to.
    pub storage_tries: BTreeMap<FixedBytes<32>, StorageTrieUpdatesSortedRef<'a>>,
}

/// Sorted trie updates used for lookups and insertions.
#[derive(PartialEq, Eq, Clone, Default, Debug)]
#[cfg_attr(any(test, feature = "serde"), derive(serde::Serialize, serde::Deserialize))]
pub struct TrieUpdatesSorted {
    /// Sorted collection of updated state nodes with corresponding paths. None indicates that a
    /// node was removed.
    account_nodes: Vec<(Nibbles, Option<BranchNodeCompact>)>,
    /// Storage tries stored by hashed address of the account the trie belongs to.
    storage_tries: B256Map<StorageTrieUpdatesSorted>,
}

impl TrieUpdatesSorted {
    /// Creates a new `TrieUpdatesSorted` with the given account nodes and storage tries.
    ///
    /// # Panics
    ///
    /// In debug mode, panics if `account_nodes` is not sorted by the `Nibbles` key,
    /// or if any storage trie's `storage_nodes` is not sorted by its `Nibbles` key.
    pub fn new(
        account_nodes: Vec<(Nibbles, Option<BranchNodeCompact>)>,
        storage_tries: B256Map<StorageTrieUpdatesSorted>,
    ) -> Self {
        debug_assert!(
            account_nodes.is_sorted_by_key(|item| &item.0),
            "account_nodes must be sorted by Nibbles key"
        );
        debug_assert!(
            storage_tries.values().all(|storage_trie| {
                storage_trie.storage_nodes.is_sorted_by_key(|item| &item.0)
            }),
            "all storage_nodes in storage_tries must be sorted by Nibbles key"
        );
        Self { account_nodes, storage_tries }
    }

    /// Returns `true` if the updates are empty.
    pub fn is_empty(&self) -> bool {
        self.account_nodes.is_empty() && self.storage_tries.is_empty()
    }

    /// Returns reference to updated account nodes.
    pub fn account_nodes_ref(&self) -> &[(Nibbles, Option<BranchNodeCompact>)] {
        &self.account_nodes
    }

    /// Returns reference to updated storage tries.
    pub const fn storage_tries_ref(&self) -> &B256Map<StorageTrieUpdatesSorted> {
        &self.storage_tries
    }

    /// Returns the total number of updates including account nodes and all storage updates.
    pub fn total_len(&self) -> usize {
        self.account_nodes.len() +
            self.storage_tries.values().map(|storage| storage.len()).sum::<usize>()
    }

    /// Extends the trie updates with another set of sorted updates.
    ///
    /// This merges the account nodes and storage tries from `other` into `self`.
    /// Account nodes are merged and re-sorted, with `other`'s values taking precedence
    /// for duplicate keys.
    ///
    /// Sorts the account nodes after extending. Sorts the storage tries after extending, for each
    /// storage trie.
    pub fn extend_ref_and_sort(&mut self, other: &Self) {
        // Extend account nodes
        extend_sorted_vec(&mut self.account_nodes, &other.account_nodes);

        // Merge storage tries
        for (hashed_address, storage_trie) in &other.storage_tries {
            self.storage_tries
                .entry(*hashed_address)
                .and_modify(|existing| existing.extend_ref(storage_trie))
                .or_insert_with(|| storage_trie.clone());
        }
    }

    /// Clears all account nodes and storage tries.
    pub fn clear(&mut self) {
        self.account_nodes.clear();
        self.storage_tries.clear();
    }

    /// Batch-merge sorted trie updates. Iterator yields **newest to oldest**.
    ///
    /// For small batches, uses `extend_ref_and_sort` loop.
    /// For large batches, uses k-way merge for O(n log k) complexity.
    pub fn merge_batch<T: AsRef<Self> + From<Self>>(iter: impl IntoIterator<Item = T>) -> T {
        let items: alloc::vec::Vec<_> = iter.into_iter().collect();
        match items.len() {
            0 => Self::default().into(),
            1 => items.into_iter().next().expect("len == 1"),
            _ => Self::merge_slice(&items).into(),
        }
    }

    /// Batch-merge sorted trie updates from a slice. Slice is **newest to oldest**.
    ///
    /// This variant takes a slice reference directly, avoiding iterator collection overhead.
    /// For small batches, uses `extend_ref_and_sort` loop.
    /// For large batches, uses k-way merge for O(n log k) complexity.
    pub fn merge_slice<T: AsRef<Self>>(items: &[T]) -> Self {
        const THRESHOLD: usize = 30;

        let k = items.len();

        if k == 0 {
            return Self::default();
        }
        if k == 1 {
            return items[0].as_ref().clone();
        }

        if k < THRESHOLD {
            // Small k: extend loop, oldest-to-newest so newer overrides older.
            let mut iter = items.iter().rev();
            let mut acc = iter.next().expect("k > 0").as_ref().clone();
            for next in iter {
                acc.extend_ref_and_sort(next.as_ref());
            }
            return acc;
        }

        Self::merge_iter(items.iter().map(AsRef::as_ref))
    }

    /// Batch-merge sorted trie updates yielded **newest to oldest**, using a k-way merge.
    ///
    /// Traverses the iterator separately for account and storage nodes without collecting its
    /// inputs. The iterator is cloned for the account-node traversal.
    pub fn merge_iter<'a>(items: impl Iterator<Item = &'a Self> + Clone) -> Self {
        let account_nodes =
            kway_merge_sorted(items.clone().map(|item| item.account_nodes.as_slice()));

        struct StorageAcc<'a> {
            slices: Vec<&'a [(Nibbles, Option<BranchNodeCompact>)]>,
        }

        let mut acc: B256Map<StorageAcc<'_>> = B256Map::default();

        for item in items {
            for (addr, storage) in &item.storage_tries {
                let entry = acc.entry(*addr).or_insert_with(|| StorageAcc { slices: Vec::new() });
                entry.slices.push(storage.storage_nodes.as_slice());
            }
        }

        let storage_tries = acc
            .into_iter()
            .map(|(addr, entry)| {
                let storage_nodes = kway_merge_sorted(entry.slices);
                (addr, StorageTrieUpdatesSorted { storage_nodes })
            })
            .collect();

        Self { account_nodes, storage_tries }
    }

    /// Merges the batch and removes overlapping keys whose mask values all differ from the merged
    /// batch value.
    ///
    /// Account trie nodes are masked at the top level, while storage trie entries are masked at the
    /// node level. For duplicate keys in the batch, later items take precedence over earlier ones.
    /// An overlapping entry is retained if any mask value is equal to the merged batch value. The
    /// order of the mask does not matter. An empty mask merges the batch without filtering.
    pub fn disjointed_merge_batch<'a>(batch: &[&'a Self], mask: &[&'a Self]) -> Self {
        let account_node_count = batch.iter().map(|item| item.account_nodes.len()).sum();
        let mut account_nodes = Vec::with_capacity(account_node_count);
        account_nodes.extend(kway_merge_disjoint_sorted(
            batch.iter().rev().map(|item| item.account_nodes.as_slice()),
            mask.iter().map(|item| item.account_nodes.as_slice()),
        ));

        struct StorageAcc<'a> {
            node_count: usize,
            slices: Vec<&'a [(Nibbles, Option<BranchNodeCompact>)]>,
        }

        #[derive(Default)]
        struct StorageMaskAcc<'a> {
            slices: Vec<&'a [(Nibbles, Option<BranchNodeCompact>)]>,
        }

        let mut storage_tries = B256Map::with_capacity_and_hasher(
            batch.iter().map(|item| item.storage_tries.len()).sum(),
            Default::default(),
        );

        for item in batch.iter().rev() {
            for (hashed_address, storage_trie) in &item.storage_tries {
                let entry = storage_tries
                    .entry(*hashed_address)
                    .or_insert_with(|| StorageAcc { node_count: 0, slices: Vec::new() });
                entry.slices.push(storage_trie.storage_nodes.as_slice());
                entry.node_count += storage_trie.storage_nodes.len();
            }
        }

        let mut storage_masks: B256Map<StorageMaskAcc<'a>> = B256Map::with_capacity_and_hasher(
            mask.iter().map(|item| item.storage_tries.len()).sum(),
            Default::default(),
        );
        for item in mask {
            for (hashed_address, storage_trie) in &item.storage_tries {
                let entry = storage_masks.entry(*hashed_address).or_default();
                entry.slices.push(storage_trie.storage_nodes.as_slice());
            }
        }

        let storage_tries = storage_tries
            .into_iter()
            .filter_map(|(hashed_address, entry)| {
                let node_count = entry.node_count;
                let storage_nodes = match storage_masks.get(&hashed_address) {
                    Some(mask_entry) => {
                        let mut storage_nodes = Vec::with_capacity(node_count);
                        storage_nodes.extend(kway_merge_disjoint_sorted(
                            entry.slices,
                            mask_entry.slices.iter().copied(),
                        ));
                        storage_nodes
                    }
                    None => kway_merge_sorted(entry.slices),
                };

                (!storage_nodes.is_empty() || mask.is_empty())
                    .then_some((hashed_address, StorageTrieUpdatesSorted { storage_nodes }))
            })
            .collect();

        Self::new(account_nodes, storage_tries)
    }
}

impl AsRef<Self> for TrieUpdatesSorted {
    fn as_ref(&self) -> &Self {
        self
    }
}

impl From<TrieUpdatesSorted> for TrieUpdates {
    fn from(sorted: TrieUpdatesSorted) -> Self {
        let mut account_nodes = HashMap::default();
        let mut removed_nodes = HashSet::default();

        for (nibbles, node) in sorted.account_nodes {
            if let Some(node) = node {
                account_nodes.insert(nibbles, node);
            } else {
                removed_nodes.insert(nibbles);
            }
        }

        let storage_tries = sorted
            .storage_tries
            .into_iter()
            .map(|(address, storage)| (address, storage.into()))
            .collect();

        Self { account_nodes, removed_nodes, storage_tries }
    }
}

/// Sorted storage trie updates reference used for serializing to file.
#[derive(PartialEq, Eq, Clone, Default, Debug)]
#[cfg_attr(any(test, feature = "serde"), derive(serde::Serialize))]
pub struct StorageTrieUpdatesSortedRef<'a> {
    /// Sorted collection of updated storage nodes with corresponding paths.
    pub storage_nodes: BTreeMap<&'a Nibbles, &'a BranchNodeCompact>,
    /// The set of removed storage node keys.
    pub removed_nodes: BTreeSet<&'a Nibbles>,
}

/// Sorted trie updates used for lookups and insertions.
#[derive(PartialEq, Eq, Clone, Default, Debug)]
#[cfg_attr(any(test, feature = "serde"), derive(serde::Serialize, serde::Deserialize))]
pub struct StorageTrieUpdatesSorted {
    /// Sorted collection of updated storage nodes with corresponding paths. None indicates a node
    /// is removed.
    pub storage_nodes: Vec<(Nibbles, Option<BranchNodeCompact>)>,
}

impl StorageTrieUpdatesSorted {
    /// Returns reference to updated storage nodes.
    pub fn storage_nodes_ref(&self) -> &[(Nibbles, Option<BranchNodeCompact>)] {
        &self.storage_nodes
    }

    /// Returns the total number of storage node updates.
    pub const fn len(&self) -> usize {
        self.storage_nodes.len()
    }

    /// Returns `true` if there are no storage node updates.
    pub const fn is_empty(&self) -> bool {
        self.storage_nodes.is_empty()
    }

    /// Extends the storage trie updates with another set of sorted updates.
    pub fn extend_ref(&mut self, other: &Self) {
        extend_sorted_vec(&mut self.storage_nodes, &other.storage_nodes);
    }

    /// Batch-merge sorted storage trie updates. Iterator yields **newest to oldest**.
    pub fn merge_batch<'a>(updates: impl IntoIterator<Item = &'a Self>) -> Self {
        let updates: Vec<_> = updates.into_iter().collect();
        Self {
            storage_nodes: kway_merge_sorted(updates.iter().map(|u| u.storage_nodes.as_slice())),
        }
    }
}

/// Excludes empty nibbles from the given iterator.
fn exclude_empty(iter: impl IntoIterator<Item = Nibbles>) -> impl Iterator<Item = Nibbles> {
    iter.into_iter().filter(|n| !n.is_empty())
}

/// Excludes empty nibbles from the given iterator of pairs where the nibbles are the key.
fn exclude_empty_from_pair<V>(
    iter: impl IntoIterator<Item = (Nibbles, V)>,
) -> impl Iterator<Item = (Nibbles, V)> {
    iter.into_iter().filter(|(n, _)| !n.is_empty())
}

impl From<StorageTrieUpdatesSorted> for StorageTrieUpdates {
    fn from(sorted: StorageTrieUpdatesSorted) -> Self {
        let mut storage_nodes = HashMap::default();
        let mut removed_nodes = HashSet::default();

        for (nibbles, node) in sorted.storage_nodes {
            if let Some(node) = node {
                storage_nodes.insert(nibbles, node);
            } else {
                removed_nodes.insert(nibbles);
            }
        }

        Self { storage_nodes, removed_nodes }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use alloy_primitives::B256;

    #[test]
    fn test_finalize_keeps_storage_updates_after_destroyed_node_removal() {
        let hashed_address = B256::with_last_byte(1);
        let path = Nibbles::from_nibbles_unchecked([0x01]);
        let node = BranchNodeCompact::default();
        let mut updates = TrieUpdates {
            storage_tries: B256Map::from_iter([(
                hashed_address,
                StorageTrieUpdates {
                    storage_nodes: HashMap::from_iter([(path, node.clone())]),
                    ..Default::default()
                },
            )]),
            ..Default::default()
        };

        updates.finalize(
            HashBuilder::default(),
            Default::default(),
            B256Map::from_iter([(hashed_address, vec![path])]),
        );

        assert_eq!(
            updates.into_sorted().storage_tries[&hashed_address].storage_nodes,
            vec![(path, Some(node))]
        );
    }

    #[test]
    fn test_trie_updates_sorted_extend_ref() {
        // Test extending with empty updates
        let mut updates1 = TrieUpdatesSorted::default();
        let updates2 = TrieUpdatesSorted::default();
        updates1.extend_ref_and_sort(&updates2);
        assert_eq!(updates1.account_nodes.len(), 0);
        assert_eq!(updates1.storage_tries.len(), 0);

        // Test extending account nodes
        let mut updates1 = TrieUpdatesSorted {
            account_nodes: vec![
                (Nibbles::from_nibbles_unchecked([0x01]), Some(BranchNodeCompact::default())),
                (Nibbles::from_nibbles_unchecked([0x03]), None),
            ],
            storage_tries: B256Map::default(),
        };
        let updates2 = TrieUpdatesSorted {
            account_nodes: vec![
                (Nibbles::from_nibbles_unchecked([0x02]), Some(BranchNodeCompact::default())),
                (Nibbles::from_nibbles_unchecked([0x03]), Some(BranchNodeCompact::default())), /* Override */
            ],
            storage_tries: B256Map::default(),
        };
        updates1.extend_ref_and_sort(&updates2);
        assert_eq!(updates1.account_nodes.len(), 3);
        // Should be sorted: 0x01, 0x02, 0x03
        assert_eq!(updates1.account_nodes[0].0, Nibbles::from_nibbles_unchecked([0x01]));
        assert_eq!(updates1.account_nodes[1].0, Nibbles::from_nibbles_unchecked([0x02]));
        assert_eq!(updates1.account_nodes[2].0, Nibbles::from_nibbles_unchecked([0x03]));
        // 0x03 should have Some value from updates2 (override)
        assert!(updates1.account_nodes[2].1.is_some());

        // Test extending storage tries
        let storage_trie1 = StorageTrieUpdatesSorted {
            storage_nodes: vec![(
                Nibbles::from_nibbles_unchecked([0x0a]),
                Some(BranchNodeCompact::default()),
            )],
        };
        let storage_trie2 = StorageTrieUpdatesSorted {
            storage_nodes: vec![(Nibbles::from_nibbles_unchecked([0x0b]), None)],
        };

        let hashed_address1 = B256::repeat_byte(1);
        let hashed_address2 = B256::repeat_byte(2);

        let mut updates1 = TrieUpdatesSorted {
            account_nodes: vec![],
            storage_tries: B256Map::from_iter([(hashed_address1, storage_trie1.clone())]),
        };
        let updates2 = TrieUpdatesSorted {
            account_nodes: vec![],
            storage_tries: B256Map::from_iter([
                (hashed_address1, storage_trie2),
                (hashed_address2, storage_trie1),
            ]),
        };
        updates1.extend_ref_and_sort(&updates2);
        assert_eq!(updates1.storage_tries.len(), 2);
        assert!(updates1.storage_tries.contains_key(&hashed_address1));
        assert!(updates1.storage_tries.contains_key(&hashed_address2));
        // Check that storage trie for hashed_address1 was extended
        let merged_storage = &updates1.storage_tries[&hashed_address1];
        assert_eq!(merged_storage.storage_nodes.len(), 2);
    }

    #[test]
    fn test_trie_updates_sorted_disjointed_merge_batch() {
        let kept_node = Nibbles::from_nibbles_unchecked([0x01]);
        let removed_node = Nibbles::from_nibbles_unchecked([0x02]);
        let kept_storage = B256::repeat_byte(3);
        let slot1 = Nibbles::from_nibbles_unchecked([0x0a]);
        let slot2 = Nibbles::from_nibbles_unchecked([0x0b]);

        let older = TrieUpdatesSorted::new(
            vec![(kept_node, Some(BranchNodeCompact::default())), (removed_node, None)],
            B256Map::from_iter([(
                kept_storage,
                StorageTrieUpdatesSorted { storage_nodes: vec![(slot1, None)] },
            )]),
        );

        let newer = TrieUpdatesSorted::new(
            vec![(kept_node, None)],
            B256Map::from_iter([(
                kept_storage,
                StorageTrieUpdatesSorted {
                    storage_nodes: vec![(slot1, Some(BranchNodeCompact::default())), (slot2, None)],
                },
            )]),
        );

        let remove_a = TrieUpdatesSorted::new(
            vec![(removed_node, Some(BranchNodeCompact::default()))],
            B256Map::from_iter([(
                kept_storage,
                StorageTrieUpdatesSorted {
                    storage_nodes: vec![(slot2, Some(BranchNodeCompact::default()))],
                },
            )]),
        );

        let remove_b = TrieUpdatesSorted::new(
            vec![(Nibbles::from_nibbles_unchecked([0x0f]), Some(BranchNodeCompact::default()))],
            B256Map::default(),
        );

        let result =
            TrieUpdatesSorted::disjointed_merge_batch(&[&older, &newer], &[&remove_b, &remove_a]);

        assert_eq!(result.account_nodes, vec![(kept_node, None)]);
        assert_eq!(result.storage_tries.len(), 1);
        assert_eq!(
            result.storage_tries.get(&kept_storage),
            Some(&StorageTrieUpdatesSorted {
                storage_nodes: vec![(slot1, Some(BranchNodeCompact::default()))],
            })
        );
    }

    #[test]
    fn test_trie_updates_sorted_disjointed_merge_batch_empty_mask_merges_batch() {
        let node = Nibbles::from_nibbles_unchecked([0x01]);
        let storage = B256::with_last_byte(2);
        let storage_node = Nibbles::from_nibbles_unchecked([0x03]);
        let empty_storage = B256::with_last_byte(4);
        let older = TrieUpdatesSorted::new(
            vec![(node, Some(BranchNodeCompact::default()))],
            B256Map::from_iter([
                (storage, StorageTrieUpdatesSorted { storage_nodes: vec![(storage_node, None)] }),
                (empty_storage, StorageTrieUpdatesSorted::default()),
            ]),
        );
        let newer = TrieUpdatesSorted::new(
            vec![(node, None)],
            B256Map::from_iter([(
                storage,
                StorageTrieUpdatesSorted {
                    storage_nodes: vec![(storage_node, Some(BranchNodeCompact::default()))],
                },
            )]),
        );
        let expected = TrieUpdatesSorted::merge_batch(vec![newer.clone(), older.clone()]);

        let result = TrieUpdatesSorted::disjointed_merge_batch(&[&older, &newer], &[]);

        assert_eq!(result, expected);
    }

    #[test]
    fn test_trie_updates_sorted_disjointed_merge_batch_removes_overlapping_batch_key() {
        let overlapping_node = Nibbles::from_nibbles_unchecked([0x03]);

        let older = TrieUpdatesSorted::new(
            vec![(overlapping_node, Some(BranchNodeCompact::default()))],
            B256Map::default(),
        );

        let newer = TrieUpdatesSorted::new(vec![(overlapping_node, None)], B256Map::default());

        let remove = TrieUpdatesSorted::new(
            vec![(overlapping_node, Some(BranchNodeCompact::default()))],
            B256Map::default(),
        );

        let result = TrieUpdatesSorted::disjointed_merge_batch(&[&older, &newer], &[&remove]);

        assert!(result.account_nodes.is_empty());
    }

    #[test]
    fn test_trie_updates_sorted_disjointed_merge_batch_keeps_equal_overlaps() {
        fn branch(mask: u16) -> BranchNodeCompact {
            BranchNodeCompact::new(mask, 0, 0, vec![], None)
        }

        let node_path = Nibbles::from_nibbles_unchecked([0x03]);
        let deleted_node_path = Nibbles::from_nibbles_unchecked([0x04]);
        let storage = B256::repeat_byte(5);
        let deleted_storage = B256::repeat_byte(6);
        let storage_node_path = Nibbles::from_nibbles_unchecked([0x0c]);
        let deleted_storage_node_path = Nibbles::from_nibbles_unchecked([0x0d]);
        let batch = TrieUpdatesSorted::new(
            vec![(node_path, Some(branch(0b1010_0101))), (deleted_node_path, None)],
            B256Map::from_iter([
                (
                    storage,
                    StorageTrieUpdatesSorted {
                        storage_nodes: vec![(storage_node_path, Some(branch(0b0011_1100)))],
                    },
                ),
                (
                    deleted_storage,
                    StorageTrieUpdatesSorted {
                        storage_nodes: vec![(deleted_storage_node_path, None)],
                    },
                ),
            ]),
        );
        let different_mask = TrieUpdatesSorted::new(
            vec![
                (node_path, Some(branch(0b0101_1010))),
                (deleted_node_path, Some(branch(0b1111_0000))),
            ],
            B256Map::from_iter([
                (
                    storage,
                    StorageTrieUpdatesSorted {
                        storage_nodes: vec![(storage_node_path, Some(branch(0b1100_0011)))],
                    },
                ),
                (
                    deleted_storage,
                    StorageTrieUpdatesSorted {
                        storage_nodes: vec![(deleted_storage_node_path, Some(branch(0b0000_1111)))],
                    },
                ),
            ]),
        );
        let equal_mask = batch.clone();

        let result =
            TrieUpdatesSorted::disjointed_merge_batch(&[&batch], &[&different_mask, &equal_mask]);
        let reversed =
            TrieUpdatesSorted::disjointed_merge_batch(&[&batch], &[&equal_mask, &different_mask]);

        assert_eq!(result, batch);
        assert_eq!(reversed, result);
    }

    #[test]
    fn test_trie_updates_sorted_disjointed_merge_batch_uses_exact_key_masking() {
        let hashed_address = B256::repeat_byte(7);
        let grandparent = Nibbles::from_nibbles_unchecked([0x05]);
        let parent = Nibbles::from_nibbles_unchecked([0x05, 0x04]);
        let child = Nibbles::from_nibbles_unchecked([0x05, 0x04, 0x03]);
        let different_node = BranchNodeCompact::new(1, 0, 0, vec![], None);

        let batch = TrieUpdatesSorted::new(
            vec![
                (grandparent, Some(BranchNodeCompact::default())),
                (parent, Some(BranchNodeCompact::default())),
                (child, Some(BranchNodeCompact::default())),
            ],
            B256Map::from_iter([(
                hashed_address,
                StorageTrieUpdatesSorted {
                    storage_nodes: vec![
                        (grandparent, Some(BranchNodeCompact::default())),
                        (parent, Some(BranchNodeCompact::default())),
                        (child, Some(BranchNodeCompact::default())),
                    ],
                },
            )]),
        );
        let mask = TrieUpdatesSorted::new(
            vec![
                (grandparent, Some(different_node.clone())),
                (parent, Some(different_node.clone())),
            ],
            B256Map::from_iter([(
                hashed_address,
                StorageTrieUpdatesSorted {
                    storage_nodes: vec![
                        (grandparent, Some(different_node.clone())),
                        (parent, Some(different_node)),
                    ],
                },
            )]),
        );

        let result = TrieUpdatesSorted::disjointed_merge_batch(&[&batch], &[&mask]);

        assert_eq!(result.account_nodes, vec![(child, Some(BranchNodeCompact::default()))]);
        assert_eq!(
            result.storage_tries.get(&hashed_address),
            Some(&StorageTrieUpdatesSorted {
                storage_nodes: vec![(child, Some(BranchNodeCompact::default()))],
            })
        );
    }

    #[test]
    fn test_trie_updates_sorted_disjointed_merge_batch_ignores_empty_storage_mask() {
        let storage = B256::repeat_byte(6);
        let slot = Nibbles::from_nibbles_unchecked([0x0d]);

        let batch = TrieUpdatesSorted::new(
            vec![],
            B256Map::from_iter([(
                storage,
                StorageTrieUpdatesSorted {
                    storage_nodes: vec![(slot, Some(BranchNodeCompact::default()))],
                },
            )]),
        );
        let mask = TrieUpdatesSorted::new(
            vec![],
            B256Map::from_iter([(storage, StorageTrieUpdatesSorted { storage_nodes: vec![] })]),
        );

        let result = TrieUpdatesSorted::disjointed_merge_batch(&[&batch], &[&mask]);

        assert_eq!(
            result.storage_tries.get(&storage),
            Some(&StorageTrieUpdatesSorted {
                storage_nodes: vec![(slot, Some(BranchNodeCompact::default()))],
            })
        );
    }

    /// Test extending with storage tries adds both nodes and removed nodes correctly
    #[test]
    fn test_trie_updates_extend_from_sorted_with_storage_tries() {
        let hashed_address = B256::repeat_byte(1);

        let mut updates = TrieUpdates::default();

        let storage_trie = StorageTrieUpdatesSorted {
            storage_nodes: vec![
                (Nibbles::from_nibbles_unchecked([0x0a]), Some(BranchNodeCompact::default())),
                (Nibbles::from_nibbles_unchecked([0x0b]), None),
            ],
        };

        let sorted = TrieUpdatesSorted {
            account_nodes: vec![],
            storage_tries: B256Map::from_iter([(hashed_address, storage_trie)]),
        };

        updates.extend_from_sorted(&sorted);

        assert_eq!(updates.storage_tries.len(), 1);
        let storage = updates.storage_tries.get(&hashed_address).unwrap();
        assert_eq!(storage.storage_nodes.len(), 1);
        assert!(storage.removed_nodes.contains(&Nibbles::from_nibbles_unchecked([0x0b])));
    }

    /// Test storage merges nodes and tracks removed nodes
    #[test]
    fn test_storage_trie_updates_extend_from_sorted_non_deleted() {
        let mut storage = StorageTrieUpdates {
            storage_nodes: HashMap::from_iter([(
                Nibbles::from_nibbles_unchecked([0x01]),
                BranchNodeCompact::default(),
            )]),
            removed_nodes: Default::default(),
        };

        let sorted = StorageTrieUpdatesSorted {
            storage_nodes: vec![
                (Nibbles::from_nibbles_unchecked([0x02]), Some(BranchNodeCompact::default())),
                (Nibbles::from_nibbles_unchecked([0x03]), None),
            ],
        };

        storage.extend_from_sorted(&sorted);
        assert_eq!(storage.storage_nodes.len(), 2);
        assert!(storage.removed_nodes.contains(&Nibbles::from_nibbles_unchecked([0x03])));
    }

    /// Test empty nibbles are filtered out during conversion (edge case bug)
    #[test]
    fn test_trie_updates_extend_from_sorted_filters_empty_nibbles() {
        let mut updates = TrieUpdates::default();

        let sorted = TrieUpdatesSorted {
            account_nodes: vec![
                (Nibbles::default(), Some(BranchNodeCompact::default())), // Empty nibbles
                (Nibbles::from_nibbles_unchecked([0x01]), Some(BranchNodeCompact::default())),
            ],
            storage_tries: B256Map::default(),
        };

        updates.extend_from_sorted(&sorted);

        // Empty nibbles should be filtered out
        assert_eq!(updates.account_nodes.len(), 1);
        assert!(updates.account_nodes.contains_key(&Nibbles::from_nibbles_unchecked([0x01])));
        assert!(!updates.account_nodes.contains_key(&Nibbles::default()));
    }

    #[test]
    fn test_trie_updates_sorted_merge_iter() {
        let path = Nibbles::from_nibbles_unchecked([1]);
        let updates = (0..31)
            .map(|index| {
                let nodes = vec![(path, (index % 2 != 0).then(BranchNodeCompact::default))];
                TrieUpdatesSorted::new(
                    nodes.clone(),
                    B256Map::from_iter([
                        (B256::ZERO, StorageTrieUpdatesSorted { storage_nodes: nodes.clone() }),
                        (
                            B256::with_last_byte(index + 1),
                            StorageTrieUpdatesSorted { storage_nodes: nodes },
                        ),
                    ]),
                )
            })
            .collect::<Vec<_>>();

        for count in [0, 1, 2, 29, 30, 31] {
            let mut expected = TrieUpdatesSorted::default();
            for update in updates[..count].iter().rev() {
                expected.extend_ref_and_sort(update);
            }

            // A forward-only iterator ensures merging does not require DoubleEndedIterator.
            let iter = (0..).take(count).map(|index| &updates[index]);
            assert_eq!(TrieUpdatesSorted::merge_iter(iter), expected);
            assert_eq!(TrieUpdatesSorted::merge_slice(&updates[..count]), expected);
        }
    }
}

/// Bincode-compatible trie updates type serde implementations.
#[cfg(feature = "serde-bincode-compat")]
pub mod serde_bincode_compat {
    use crate::{BranchNodeCompact, Nibbles};
    use alloc::{borrow::Cow, vec::Vec};
    use alloy_primitives::map::{B256Map, HashMap, HashSet};
    use core::fmt;
    use serde::{
        de::{Error as _, SeqAccess, Visitor},
        Deserialize, Deserializer, Serialize, Serializer,
    };
    use serde_with::{DeserializeAs, SerializeAs};

    /// Bincode-compatible [`super::TrieUpdates`] serde implementation.
    ///
    /// Intended to use with the [`serde_with::serde_as`] macro in the following way:
    /// ```rust
    /// use reth_trie_common::{serde_bincode_compat, updates::TrieUpdates};
    /// use serde::{Deserialize, Serialize};
    /// use serde_with::serde_as;
    ///
    /// #[serde_as]
    /// #[derive(Serialize, Deserialize)]
    /// struct Data {
    ///     #[serde_as(as = "serde_bincode_compat::updates::TrieUpdates")]
    ///     trie_updates: TrieUpdates,
    /// }
    /// ```
    #[derive(Debug, Serialize, Deserialize)]
    pub struct TrieUpdates<'a> {
        account_nodes: Cow<'a, HashMap<Nibbles, BranchNodeCompact>>,
        removed_nodes: Cow<'a, HashSet<Nibbles>>,
        storage_tries: B256Map<StorageTrieUpdates<'a>>,
    }

    impl<'a> From<&'a super::TrieUpdates> for TrieUpdates<'a> {
        fn from(value: &'a super::TrieUpdates) -> Self {
            Self {
                account_nodes: Cow::Borrowed(&value.account_nodes),
                removed_nodes: Cow::Borrowed(&value.removed_nodes),
                storage_tries: value.storage_tries.iter().map(|(k, v)| (*k, v.into())).collect(),
            }
        }
    }

    impl<'a> From<TrieUpdates<'a>> for super::TrieUpdates {
        fn from(value: TrieUpdates<'a>) -> Self {
            Self {
                account_nodes: value.account_nodes.into_owned(),
                removed_nodes: value.removed_nodes.into_owned(),
                storage_tries: value
                    .storage_tries
                    .into_iter()
                    .map(|(k, v)| (k, v.into()))
                    .collect(),
            }
        }
    }

    impl SerializeAs<super::TrieUpdates> for TrieUpdates<'_> {
        fn serialize_as<S>(source: &super::TrieUpdates, serializer: S) -> Result<S::Ok, S::Error>
        where
            S: Serializer,
        {
            TrieUpdates::from(source).serialize(serializer)
        }
    }

    impl<'de> DeserializeAs<'de, super::TrieUpdates> for TrieUpdates<'de> {
        fn deserialize_as<D>(deserializer: D) -> Result<super::TrieUpdates, D::Error>
        where
            D: Deserializer<'de>,
        {
            TrieUpdates::deserialize(deserializer).map(Into::into)
        }
    }

    /// Bincode-compatible [`super::StorageTrieUpdates`] serde implementation.
    ///
    /// Intended to use with the [`serde_with::serde_as`] macro in the following way:
    /// ```rust
    /// use reth_trie_common::{serde_bincode_compat, updates::StorageTrieUpdates};
    /// use serde::{Deserialize, Serialize};
    /// use serde_with::serde_as;
    ///
    /// #[serde_as]
    /// #[derive(Serialize, Deserialize)]
    /// struct Data {
    ///     #[serde_as(as = "serde_bincode_compat::updates::StorageTrieUpdates")]
    ///     trie_updates: StorageTrieUpdates,
    /// }
    /// ```
    #[derive(Debug, Serialize, Deserialize)]
    pub struct StorageTrieUpdates<'a> {
        storage_nodes: Cow<'a, HashMap<Nibbles, BranchNodeCompact>>,
        removed_nodes: Cow<'a, HashSet<Nibbles>>,
    }

    impl<'a> From<&'a super::StorageTrieUpdates> for StorageTrieUpdates<'a> {
        fn from(value: &'a super::StorageTrieUpdates) -> Self {
            Self {
                storage_nodes: Cow::Borrowed(&value.storage_nodes),
                removed_nodes: Cow::Borrowed(&value.removed_nodes),
            }
        }
    }

    impl<'a> From<StorageTrieUpdates<'a>> for super::StorageTrieUpdates {
        fn from(value: StorageTrieUpdates<'a>) -> Self {
            Self {
                storage_nodes: value.storage_nodes.into_owned(),
                removed_nodes: value.removed_nodes.into_owned(),
            }
        }
    }

    impl SerializeAs<super::StorageTrieUpdates> for StorageTrieUpdates<'_> {
        fn serialize_as<S>(
            source: &super::StorageTrieUpdates,
            serializer: S,
        ) -> Result<S::Ok, S::Error>
        where
            S: Serializer,
        {
            StorageTrieUpdates::from(source).serialize(serializer)
        }
    }

    impl<'de> DeserializeAs<'de, super::StorageTrieUpdates> for StorageTrieUpdates<'de> {
        fn deserialize_as<D>(deserializer: D) -> Result<super::StorageTrieUpdates, D::Error>
        where
            D: Deserializer<'de>,
        {
            StorageTrieUpdates::deserialize(deserializer).map(Into::into)
        }
    }

    /// Bincode-compatible [`super::TrieUpdatesSorted`] serde implementation.
    ///
    /// Intended to use with the [`serde_with::serde_as`] macro in the following way:
    /// ```rust
    /// use reth_trie_common::{serde_bincode_compat, updates::TrieUpdatesSorted};
    /// use serde::{Deserialize, Serialize};
    /// use serde_with::serde_as;
    ///
    /// #[serde_as]
    /// #[derive(Serialize, Deserialize)]
    /// struct Data {
    ///     #[serde_as(as = "serde_bincode_compat::updates::TrieUpdatesSorted")]
    ///     trie_updates: TrieUpdatesSorted,
    /// }
    /// ```
    #[derive(Debug, Serialize, Deserialize)]
    pub struct TrieUpdatesSorted<'a> {
        account_nodes: Cow<'a, [(Nibbles, Option<BranchNodeCompact>)]>,
        storage_tries: B256Map<StorageTrieUpdatesSorted<'a>>,
    }

    impl<'a> From<&'a super::TrieUpdatesSorted> for TrieUpdatesSorted<'a> {
        fn from(value: &'a super::TrieUpdatesSorted) -> Self {
            Self {
                account_nodes: Cow::Borrowed(&value.account_nodes),
                storage_tries: value.storage_tries.iter().map(|(k, v)| (*k, v.into())).collect(),
            }
        }
    }

    impl<'a> From<TrieUpdatesSorted<'a>> for super::TrieUpdatesSorted {
        fn from(value: TrieUpdatesSorted<'a>) -> Self {
            Self {
                account_nodes: value.account_nodes.into_owned(),
                storage_tries: value
                    .storage_tries
                    .into_iter()
                    .map(|(k, v)| (k, v.into()))
                    .collect(),
            }
        }
    }

    impl SerializeAs<super::TrieUpdatesSorted> for TrieUpdatesSorted<'_> {
        fn serialize_as<S>(
            source: &super::TrieUpdatesSorted,
            serializer: S,
        ) -> Result<S::Ok, S::Error>
        where
            S: Serializer,
        {
            TrieUpdatesSorted::from(source).serialize(serializer)
        }
    }

    impl<'de> DeserializeAs<'de, super::TrieUpdatesSorted> for TrieUpdatesSorted<'de> {
        fn deserialize_as<D>(deserializer: D) -> Result<super::TrieUpdatesSorted, D::Error>
        where
            D: Deserializer<'de>,
        {
            TrieUpdatesSorted::deserialize(deserializer).map(Into::into)
        }
    }

    /// Bincode-compatible [`super::StorageTrieUpdatesSorted`] serde implementation.
    ///
    /// Intended to use with the [`serde_with::serde_as`] macro in the following way:
    /// ```rust
    /// use reth_trie_common::{serde_bincode_compat, updates::StorageTrieUpdatesSorted};
    /// use serde::{Deserialize, Serialize};
    /// use serde_with::serde_as;
    ///
    /// #[serde_as]
    /// #[derive(Serialize, Deserialize)]
    /// struct Data {
    ///     #[serde_as(as = "serde_bincode_compat::updates::StorageTrieUpdatesSorted")]
    ///     trie_updates: StorageTrieUpdatesSorted,
    /// }
    /// ```
    #[derive(Debug, Serialize)]
    pub struct StorageTrieUpdatesSorted<'a> {
        storage_nodes: Cow<'a, [(Nibbles, Option<BranchNodeCompact>)]>,
    }

    impl<'de, 'a> Deserialize<'de> for StorageTrieUpdatesSorted<'a> {
        fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
        where
            D: Deserializer<'de>,
        {
            struct StorageTrieUpdatesSortedVisitor;

            impl<'de> Visitor<'de> for StorageTrieUpdatesSortedVisitor {
                type Value = Vec<(Nibbles, Option<BranchNodeCompact>)>;

                fn expecting(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
                    formatter.write_str("storage trie updates with an optional legacy wipe marker")
                }

                fn visit_seq<A>(self, mut seq: A) -> Result<Self::Value, A::Error>
                where
                    A: SeqAccess<'de>,
                {
                    let len = seq.size_hint().unwrap_or_default();
                    let storage_nodes = match len {
                        1 => {
                            seq.next_element()?.ok_or_else(|| A::Error::invalid_length(0, &self))?
                        }
                        2 => {
                            let _: bool = seq
                                .next_element()?
                                .ok_or_else(|| A::Error::invalid_length(0, &self))?;
                            seq.next_element()?.ok_or_else(|| A::Error::invalid_length(1, &self))?
                        }
                        _ => return Err(A::Error::invalid_length(len, &self)),
                    };

                    Ok(storage_nodes)
                }
            }

            // Bincode uses the supplied tuple length for the current format, while MessagePack
            // exposes the encoded sequence length so legacy ExEx WAL entries can still be read.
            deserializer
                .deserialize_tuple(1, StorageTrieUpdatesSortedVisitor)
                .map(|storage_nodes| Self { storage_nodes: Cow::Owned(storage_nodes) })
        }
    }

    impl<'a> From<&'a super::StorageTrieUpdatesSorted> for StorageTrieUpdatesSorted<'a> {
        fn from(value: &'a super::StorageTrieUpdatesSorted) -> Self {
            Self { storage_nodes: Cow::Borrowed(&value.storage_nodes) }
        }
    }

    impl<'a> From<StorageTrieUpdatesSorted<'a>> for super::StorageTrieUpdatesSorted {
        fn from(value: StorageTrieUpdatesSorted<'a>) -> Self {
            Self { storage_nodes: value.storage_nodes.into_owned() }
        }
    }

    impl SerializeAs<super::StorageTrieUpdatesSorted> for StorageTrieUpdatesSorted<'_> {
        fn serialize_as<S>(
            source: &super::StorageTrieUpdatesSorted,
            serializer: S,
        ) -> Result<S::Ok, S::Error>
        where
            S: Serializer,
        {
            StorageTrieUpdatesSorted::from(source).serialize(serializer)
        }
    }

    impl<'de> DeserializeAs<'de, super::StorageTrieUpdatesSorted> for StorageTrieUpdatesSorted<'de> {
        fn deserialize_as<D>(deserializer: D) -> Result<super::StorageTrieUpdatesSorted, D::Error>
        where
            D: Deserializer<'de>,
        {
            StorageTrieUpdatesSorted::deserialize(deserializer).map(Into::into)
        }
    }

    #[cfg(test)]
    mod tests {
        use crate::{
            serde_bincode_compat,
            updates::{
                StorageTrieUpdates, StorageTrieUpdatesSorted, TrieUpdates, TrieUpdatesSorted,
            },
            BranchNodeCompact, Nibbles,
        };
        use alloy_primitives::B256;
        use serde::{Deserialize, Serialize};
        use serde_with::serde_as;

        #[test]
        fn test_trie_updates_bincode_roundtrip() {
            #[serde_as]
            #[derive(Debug, PartialEq, Eq, Serialize, Deserialize)]
            struct Data {
                #[serde_as(as = "serde_bincode_compat::updates::TrieUpdates")]
                trie_updates: TrieUpdates,
            }

            let mut data = Data { trie_updates: TrieUpdates::default() };
            let encoded = bincode::serialize(&data).unwrap();
            let decoded: Data = bincode::deserialize(&encoded).unwrap();
            assert_eq!(decoded, data);

            data.trie_updates
                .removed_nodes
                .insert(Nibbles::from_nibbles_unchecked([0x0b, 0x0e, 0x0e, 0x0f]));
            let encoded = bincode::serialize(&data).unwrap();
            let decoded: Data = bincode::deserialize(&encoded).unwrap();
            assert_eq!(decoded, data);

            data.trie_updates.account_nodes.insert(
                Nibbles::from_nibbles_unchecked([0x0d, 0x0e, 0x0a, 0x0d]),
                BranchNodeCompact::default(),
            );
            let encoded = bincode::serialize(&data).unwrap();
            let decoded: Data = bincode::deserialize(&encoded).unwrap();
            assert_eq!(decoded, data);

            data.trie_updates.storage_tries.insert(B256::default(), StorageTrieUpdates::default());
            let encoded = bincode::serialize(&data).unwrap();
            let decoded: Data = bincode::deserialize(&encoded).unwrap();
            assert_eq!(decoded, data);
        }

        #[test]
        fn test_storage_trie_updates_bincode_roundtrip() {
            #[serde_as]
            #[derive(Debug, PartialEq, Eq, Serialize, Deserialize)]
            struct Data {
                #[serde_as(as = "serde_bincode_compat::updates::StorageTrieUpdates")]
                trie_updates: StorageTrieUpdates,
            }

            let mut data = Data { trie_updates: StorageTrieUpdates::default() };
            let encoded = bincode::serialize(&data).unwrap();
            let decoded: Data = bincode::deserialize(&encoded).unwrap();
            assert_eq!(decoded, data);

            data.trie_updates
                .removed_nodes
                .insert(Nibbles::from_nibbles_unchecked([0x0b, 0x0e, 0x0e, 0x0f]));
            let encoded = bincode::serialize(&data).unwrap();
            let decoded: Data = bincode::deserialize(&encoded).unwrap();
            assert_eq!(decoded, data);

            data.trie_updates.storage_nodes.insert(
                Nibbles::from_nibbles_unchecked([0x0d, 0x0e, 0x0a, 0x0d]),
                BranchNodeCompact::default(),
            );
            let encoded = bincode::serialize(&data).unwrap();
            let decoded: Data = bincode::deserialize(&encoded).unwrap();
            assert_eq!(decoded, data);
        }

        #[test]
        fn test_trie_updates_sorted_bincode_roundtrip() {
            #[serde_as]
            #[derive(Debug, PartialEq, Eq, Serialize, Deserialize)]
            struct Data {
                #[serde_as(as = "serde_bincode_compat::updates::TrieUpdatesSorted")]
                trie_updates: TrieUpdatesSorted,
            }

            let mut data = Data { trie_updates: TrieUpdatesSorted::default() };
            let encoded = bincode::serialize(&data).unwrap();
            let decoded: Data = bincode::deserialize(&encoded).unwrap();
            assert_eq!(decoded, data);

            data.trie_updates.account_nodes.push((
                Nibbles::from_nibbles_unchecked([0x0d, 0x0e, 0x0a, 0x0d]),
                Some(BranchNodeCompact::default()),
            ));
            let encoded = bincode::serialize(&data).unwrap();
            let decoded: Data = bincode::deserialize(&encoded).unwrap();
            assert_eq!(decoded, data);

            data.trie_updates
                .account_nodes
                .push((Nibbles::from_nibbles_unchecked([0x0f, 0x0f, 0x0f, 0x0f]), None));
            let encoded = bincode::serialize(&data).unwrap();
            let decoded: Data = bincode::deserialize(&encoded).unwrap();
            assert_eq!(decoded, data);

            data.trie_updates
                .storage_tries
                .insert(B256::default(), StorageTrieUpdatesSorted::default());
            let encoded = bincode::serialize(&data).unwrap();
            let decoded: Data = bincode::deserialize(&encoded).unwrap();
            assert_eq!(decoded, data);
        }

        #[test]
        fn test_storage_trie_updates_sorted_bincode_roundtrip() {
            #[serde_as]
            #[derive(Debug, PartialEq, Eq, Serialize, Deserialize)]
            struct Data {
                #[serde_as(as = "serde_bincode_compat::updates::StorageTrieUpdatesSorted")]
                trie_updates: StorageTrieUpdatesSorted,
            }

            let mut data = Data { trie_updates: StorageTrieUpdatesSorted::default() };
            let encoded = bincode::serialize(&data).unwrap();
            let decoded: Data = bincode::deserialize(&encoded).unwrap();
            assert_eq!(decoded, data);

            data.trie_updates.storage_nodes.push((
                Nibbles::from_nibbles_unchecked([0x0d, 0x0e, 0x0a, 0x0d]),
                Some(BranchNodeCompact::default()),
            ));
            let encoded = bincode::serialize(&data).unwrap();
            let decoded: Data = bincode::deserialize(&encoded).unwrap();
            assert_eq!(decoded, data);

            data.trie_updates
                .storage_nodes
                .push((Nibbles::from_nibbles_unchecked([0x0a, 0x0a, 0x0a, 0x0a]), None));
            let encoded = bincode::serialize(&data).unwrap();
            let decoded: Data = bincode::deserialize(&encoded).unwrap();
            assert_eq!(decoded, data);
        }
    }
}

#[cfg(all(test, feature = "serde"))]
mod serde_tests {
    use super::*;

    #[test]
    fn test_trie_updates_serde_roundtrip() {
        let mut default_updates = TrieUpdates::default();
        let updates_serialized = serde_json::to_string(&default_updates).unwrap();
        let updates_deserialized: TrieUpdates = serde_json::from_str(&updates_serialized).unwrap();
        assert_eq!(updates_deserialized, default_updates);

        default_updates
            .removed_nodes
            .insert(Nibbles::from_nibbles_unchecked([0x0b, 0x0e, 0x0e, 0x0f]));
        let updates_serialized = serde_json::to_string(&default_updates).unwrap();
        let updates_deserialized: TrieUpdates = serde_json::from_str(&updates_serialized).unwrap();
        assert_eq!(updates_deserialized, default_updates);

        default_updates.account_nodes.insert(
            Nibbles::from_nibbles_unchecked([0x0d, 0x0e, 0x0a, 0x0d]),
            BranchNodeCompact::default(),
        );
        let updates_serialized = serde_json::to_string(&default_updates).unwrap();
        let updates_deserialized: TrieUpdates = serde_json::from_str(&updates_serialized).unwrap();
        assert_eq!(updates_deserialized, default_updates);

        default_updates.storage_tries.insert(B256::default(), StorageTrieUpdates::default());
        let updates_serialized = serde_json::to_string(&default_updates).unwrap();
        let updates_deserialized: TrieUpdates = serde_json::from_str(&updates_serialized).unwrap();
        assert_eq!(updates_deserialized, default_updates);
    }

    #[test]
    fn test_storage_trie_updates_serde_roundtrip() {
        let mut default_updates = StorageTrieUpdates::default();
        let updates_serialized = serde_json::to_string(&default_updates).unwrap();
        let updates_deserialized: StorageTrieUpdates =
            serde_json::from_str(&updates_serialized).unwrap();
        assert_eq!(updates_deserialized, default_updates);

        default_updates
            .removed_nodes
            .insert(Nibbles::from_nibbles_unchecked([0x0b, 0x0e, 0x0e, 0x0f]));
        let updates_serialized = serde_json::to_string(&default_updates).unwrap();
        let updates_deserialized: StorageTrieUpdates =
            serde_json::from_str(&updates_serialized).unwrap();
        assert_eq!(updates_deserialized, default_updates);

        default_updates.storage_nodes.insert(
            Nibbles::from_nibbles_unchecked([0x0d, 0x0e, 0x0a, 0x0d]),
            BranchNodeCompact::default(),
        );
        let updates_serialized = serde_json::to_string(&default_updates).unwrap();
        let updates_deserialized: StorageTrieUpdates =
            serde_json::from_str(&updates_serialized).unwrap();
        assert_eq!(updates_deserialized, default_updates);
    }
}

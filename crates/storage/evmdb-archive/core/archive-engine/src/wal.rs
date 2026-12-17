//! Block spans outlive the transaction index, including after a prune.
//! Store the first ordinal in each immutable header row; the next header
//! (or catalog.next_tx at the tip) delimits the block, even if empty.
//! BAL metadata and a replay checksum accompany it. The BAL column
//! contains raw payloads only. Transaction keys live in the append-only WAL
//! until the corresponding TXE3 epoch is published.
use super::*;
use SegmentKind::*;
use archive_primitives::crc32c_update;

const BAD: Error = Error::Corrupt("missing or invalid static replay row");

pub(super) struct Body {
    pub first: u64,
    header: Vec<u8>,
    bal_hash: Option<B256>,
    has_bal: bool,
    tx_hash_crc: u32,
}

// A reopened engine might have been given a different hash function.
// Validate reconstructed keys even after their index epochs were pruned.
fn tx_hash_crc(txs: &[TxRecord]) -> u32 {
    txs.iter().fold(0, |crc, tx| crc32c_update(crc, &tx.hash.0))
}

impl Body {
    fn encode(b: &BlockData, first: u64) -> Vec<u8> {
        let mut row =
            Vec::with_capacity(b.header_bytes.len() + 13 + 32 * usize::from(b.bal_hash.is_some()));
        row.extend_from_slice(&b.header_bytes);
        if let Some(hash) = b.bal_hash {
            row.extend(hash.0);
        }
        row.extend(tx_hash_crc(&b.txs).to_le_bytes());
        row.extend(first.to_le_bytes());
        row.push(u8::from(b.bal_bytes.is_some()) | (u8::from(b.bal_hash.is_some()) << 1));
        row
    }

    fn decode(mut row: Vec<u8>) -> Result<Self> {
        let flags = row.pop().filter(|f| *f <= 3).ok_or(BAD)?;
        let (header, first) = row.split_last_chunk().ok_or(BAD)?;
        let first = u64::from_le_bytes(*first);
        let (mut header, crc) = header.split_last_chunk().ok_or(BAD)?;
        let tx_hash_crc = u32::from_le_bytes(*crc);
        let bal_hash = if flags & 2 != 0 {
            let (bytes, key) = header.split_last_chunk().ok_or(BAD)?;
            header = bytes;
            Some(B256(*key))
        } else {
            None
        };
        row.truncate(header.len());
        Ok(Self {
            first,
            tx_hash_crc,
            header: row,
            bal_hash,
            has_bal: flags & 1 != 0,
        })
    }
}

impl<E: IoEngine> HybridArchiveEngine<E> {
    pub(super) fn body(&mut self, n: u64) -> Result<Body> {
        Body::decode(self.statics.get_row(&mut self.io, Headers, n)?.ok_or(BAD)?)
    }

    pub fn get_header(&mut self, n: BlockNumber) -> Result<Option<Vec<u8>>> {
        self.ready()?;
        self.statics
            .get_row(&mut self.io, Headers, n)?
            .map(|row| Ok(Body::decode(row)?.header))
            .transpose()
    }

    pub fn get_headers_batch(&mut self, ids: &[BlockNumber]) -> Result<Vec<Option<Vec<u8>>>> {
        self.ready()?;
        self.statics
            .get_rows_batch(&mut self.io, Headers, ids)?
            .into_iter()
            .map(|row| row.map(|r| Ok(Body::decode(r)?.header)).transpose())
            .collect()
    }

    pub(super) fn append(&mut self, b: &BlockData) -> Result<()> {
        let n = b.block_number;
        let first = self.catalog.next_tx;
        let end = first
            .checked_add(b.txs.len() as u64)
            .ok_or(Error::InvalidInput("transaction number exhausted"))?;
        let s = &mut self.statics;
        let io = &mut self.io;
        s.append_row(io, Headers, n, n, &Body::encode(b, first))?;
        s.append_header_hash(io, n, b.header_hash)?;
        if let Some(bytes) = &b.bal_bytes {
            s.append_row(io, BlockAccessLists, n, n, bytes)?;
        }
        for (id, tx) in (first..end).zip(&b.txs) {
            s.append_row(io, Transactions, id, n, &tx.tx_bytes)?;
            s.append_row(io, Receipts, id, n, &tx.receipt_bytes)?;
            s.append_sender(io, id, n, tx.sender)?;
        }
        s.append_account_changesets(io, n, &b.account_changes)?;
        s.append_storage_changesets(io, n, &b.storage_changes)?;
        for (id, tx) in (first..end).zip(&b.txs) {
            self.insert_tx(id, tx.hash)?;
        }
        let sealed = self.catalog.tables[TX].sealed;
        if sealed > first {
            self.catalog.tx_wal = Vec::new();
        }
        let skip = sealed.saturating_sub(first) as usize;
        self.catalog
            .tx_wal
            .extend(b.txs[skip..].iter().map(|tx| tx.hash));
        self.insert_bal(n, b.bal_hash)?;
        self.history(n, &b.account_changes, &b.storage_changes)?;
        self.catalog.next_tx = end;
        Ok(())
    }

    fn insert_tx(&mut self, id: u64, key: B256) -> Result<()> {
        self.tx
            .insert(&mut self.catalog.view(&mut self.io), key, id)?;
        if self.tx.l0_len() == 0 {
            self.catalog.tables[TX].sealed = id + 1;
        }
        Ok(())
    }
    fn insert_bal(&mut self, n: u64, bal: Option<B256>) -> Result<()> {
        if let Some(key) = bal {
            if self.bal.l0_len() == 0 {
                self.catalog.tables[BAL].sealed = n;
            }
            self.bal
                .insert(&mut self.catalog.view(&mut self.io), key, n)?;
        }
        if self.bal.l0_len() == 0 {
            self.catalog.tables[BAL].sealed = n + 1;
        }
        Ok(())
    }
    fn history(
        &mut self,
        n: u64,
        accounts: &[AccountChangeEntry],
        storage: &[StorageChangeEntry],
    ) -> Result<()> {
        // History thresholds rotate *before* the first insert into a new
        // block. A length of one here therefore marks the new suffix start.
        for e in accounts {
            self.acct
                .insert(&mut self.catalog.view(&mut self.io), e.address.0, n)?;
            if self.acct.l0_len() == 1 {
                self.catalog.tables[ACCOUNT].sealed = n;
            }
        }
        for e in storage {
            self.stor.insert(
                &mut self.catalog.view(&mut self.io),
                storage_key(e.address, e.slot),
                n,
            )?;
            if self.stor.l0_len() == 1 {
                self.catalog.tables[STORAGE].sealed = n;
            }
        }
        if self.acct.l0_len() == 0 {
            self.catalog.tables[ACCOUNT].sealed = n + 1;
        }
        if self.stor.l0_len() == 0 {
            self.catalog.tables[STORAGE].sealed = n + 1;
        }
        Ok(())
    }

    pub(super) fn replay_indices(&mut self) -> Result<()> {
        if !self.manifest.has_blocks {
            return Ok(());
        }
        let [tx, bal, acct, stor] = self.catalog.tables.each_ref().map(|t| t.sealed);
        // A smaller capacity on reopen can seal new epochs mid-suffix.
        // Keep the published slot unchanged until the next commit.
        for i in 0..self.catalog.tx_wal.len() {
            self.insert_tx(tx + i as u64, self.catalog.tx_wal[i])?;
        }
        let consumed = (self.catalog.tables[TX].sealed - tx) as usize;
        if consumed > 0 {
            self.catalog.tx_wal = self.catalog.tx_wal.split_off(consumed);
        }
        for n in bal.min(acct).min(stor)..=self.manifest.static_tip_block {
            if n >= bal {
                let hash = self.body(n)?.bal_hash;
                self.insert_bal(n, hash)?;
            }
            let a = if n >= acct {
                self.statics
                    .get_block_account_changesets(&mut self.io, n)?
                    .ok_or(BAD)?
            } else {
                Vec::new()
            };
            let s = if n >= stor {
                self.statics
                    .get_block_storage_changesets(&mut self.io, n)?
                    .ok_or(BAD)?
            } else {
                Vec::new()
            };
            self.history(n, &a, &s)?;
        }
        Ok(())
    }

    /// Materialize retained blocks, including their original transaction keys.
    /// Compact tags cannot recover an opaque 256-bit key. For sealed rows
    /// supply EngineConfig::replay_tx_hash on open; never manufacture a hash.
    pub fn read_replay_blocks(
        &mut self,
        range: RangeInclusive<BlockNumber>,
    ) -> Result<Vec<BlockData>> {
        self.ready()?;
        let mut blocks = Vec::new();
        let mut next = None;
        for n in range {
            let body = match next.take() {
                Some(body) => body,
                None => self.body(n)?,
            };
            next = if n < self.manifest.static_tip_block {
                Some(self.body(n + 1)?)
            } else {
                None
            };
            let end = next.as_ref().map_or(self.catalog.next_tx, |b| b.first);
            if end < body.first || end > self.catalog.next_tx {
                return Err(BAD);
            }
            let ids: Vec<_> = (body.first..end).collect();
            let mut txs = Vec::with_capacity(ids.len());
            let rows = self.get_transactions_batch(&ids)?;
            let receipts = self.get_receipts_batch(&ids)?;
            let senders = self.get_senders_batch(&ids)?;
            for (((id, row), receipt), sender) in
                ids.into_iter().zip(rows).zip(receipts).zip(senders)
            {
                let tx_bytes = row.ok_or(BAD)?;
                let hash = match id.checked_sub(self.catalog.tables[TX].sealed) {
                    Some(i) => *self.catalog.tx_wal.get(i as usize).ok_or(BAD)?,
                    None => {
                        let hash = self.cfg.replay_tx_hash.ok_or(Error::InvalidConfig(
                            "sealed block replay requires replay_tx_hash",
                        ))?;
                        hash(&tx_bytes)
                    }
                };
                txs.push(TxRecord {
                    hash,
                    sender: sender.ok_or(BAD)?,
                    tx_bytes,
                    receipt_bytes: receipt.ok_or(BAD)?,
                });
            }
            if tx_hash_crc(&txs) != body.tx_hash_crc {
                return Err(Error::Corrupt("replayed transaction hash mismatch"));
            }
            let bal_bytes = self.get_bal_by_block(n)?;
            if bal_bytes.is_some() != body.has_bal {
                return Err(BAD);
            }
            blocks.push(BlockData {
                block_number: n,
                header_bytes: body.header,
                header_hash: self.get_header_hash(n)?.ok_or(BAD)?,
                bal_bytes,
                bal_hash: body.bal_hash,
                txs,
                account_changes: self.get_block_account_changesets(n)?.ok_or(BAD)?,
                storage_changes: self.get_block_storage_changesets(n)?.ok_or(BAD)?,
            });
        }
        Ok(blocks)
    }
}

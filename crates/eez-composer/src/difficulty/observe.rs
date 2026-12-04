//! Request-local evidence for one quote. The blocking quote worker opens a
//! [`Scope`]; L1 executions on the same thread report their net storage
//! changes and the builder-chosen opcodes they execute. Nothing is collected,
//! and no step hook is requested, while no scope is open.

use std::{
    cell::RefCell,
    collections::{BTreeMap, BTreeSet},
    marker::PhantomData,
    rc::Rc,
};

use alloy_primitives::{Address, B256, Log, U256};
use evm2::{
    EvmTypesHost, Inspector, PendingState,
    evm::inspector::{InspectorConfig, OpcodeSet},
    interpreter::{Interpreter, Message, MessageResult},
};

use super::window::SlotKey;

/// Opcodes whose values the L1 builder/proposer chooses. BLOCKHASH, NUMBER,
/// TIMESTAMP, BASEFEE and BLOBBASEFEE are known when composing and are ignored.
pub const UNPREDICTABLE: [(u8, &str); 3] =
    [(0x41, "COINBASE"), (0x44, "PREVRANDAO"), (0x45, "GASLIMIT")];

const MAX_CHANGED_SLOTS: usize = 4096;
const MAX_OPCODE_SITES: usize = 256;

pub fn opcode_name(opcode: u8) -> &'static str {
    UNPREDICTABLE
        .iter()
        .find_map(|(op, name)| (*op == opcode).then_some(*name))
        .unwrap_or("UNKNOWN")
}

/// Slots whose final value differs from their value before the transaction.
/// Reads and writes that end where they started are absent from evm2's
/// changed-slot view, so they never count.
pub fn changed_slots(state: &PendingState) -> Vec<SlotKey> {
    state
        .account_changes()
        .flat_map(|account| {
            account
                .storage
                .changed_slots()
                .map(move |(key, _)| (account.address, B256::from(*key)))
        })
        .collect()
}

/// Facts gathered from the L1 side of one simulated request.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Observation {
    pub changed: BTreeSet<SlotKey>,
    /// `(opcode, storage context, code address) -> executions`.
    pub opcodes: BTreeMap<(u8, Address, Address), u64>,
    pub truncated: bool,
}

impl Observation {
    pub fn record_slots(&mut self, slots: impl IntoIterator<Item = SlotKey>) {
        for slot in slots {
            if self.changed.len() < MAX_CHANGED_SLOTS || self.changed.contains(&slot) {
                self.changed.insert(slot);
            } else {
                self.truncated = true;
            }
        }
    }

    pub fn record_opcode(&mut self, opcode: u8, context: Address, code: Address) {
        let key = (opcode, context, code);
        if let Some(count) = self.opcodes.get_mut(&key) {
            *count = count.saturating_add(1);
        } else if self.opcodes.len() < MAX_OPCODE_SITES {
            self.opcodes.insert(key, 1);
        } else {
            self.truncated = true;
        }
    }
}

struct Collector {
    chain_id: u64,
    observation: Observation,
}

thread_local! {
    static ACTIVE: RefCell<Option<Collector>> = const { RefCell::new(None) };
}

/// Must stay on the thread that runs the synchronous EVM executions; dropping
/// it (including on unwind) restores any enclosing scope.
pub struct Scope {
    previous: Option<Collector>,
    _thread: PhantomData<Rc<()>>,
}

impl Scope {
    /// Collect L1 evidence for executions on `l1_chain_id` only.
    pub fn begin(l1_chain_id: u64) -> Self {
        let previous = ACTIVE.with(|active| {
            active.replace(Some(Collector {
                chain_id: l1_chain_id,
                observation: Observation::default(),
            }))
        });
        Self {
            previous,
            _thread: PhantomData,
        }
    }

    pub fn finish(self) -> Observation {
        let collector = ACTIVE.with(RefCell::take);
        drop(self);
        collector.map(|c| c.observation).unwrap_or_default()
    }
}

impl std::fmt::Debug for Scope {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Scope").finish_non_exhaustive()
    }
}

impl Drop for Scope {
    fn drop(&mut self) {
        ACTIVE.with(|active| {
            active.replace(self.previous.take());
        });
    }
}

/// Whether executions on `chain_id` are currently assessed.
pub fn active(chain_id: u64) -> bool {
    ACTIVE.with(|active| {
        active
            .borrow()
            .as_ref()
            .is_some_and(|c| c.chain_id == chain_id)
    })
}

/// Report one execution's pending changes. Rejected or reverted frames may be
/// reported too: the assessment is an upper bound of what L1 may touch.
pub fn record_changes(chain_id: u64, state: &PendingState) {
    ACTIVE.with(|active| {
        if let Some(c) = active.borrow_mut().as_mut()
            && c.chain_id == chain_id
        {
            c.observation.record_slots(changed_slots(state));
        }
    });
}

/// Wrap an execution's inspector. Without a matching scope this only forwards
/// to `inner` and requests no additional step hooks.
pub fn observe<I>(inner: I, chain_id: u64) -> Observer<I> {
    Observer {
        inner,
        active: active(chain_id),
    }
}

pub struct Observer<I> {
    inner: I,
    active: bool,
}

impl<I> std::fmt::Debug for Observer<I> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Observer")
            .field("active", &self.active)
            .finish_non_exhaustive()
    }
}

impl<I> Observer<I> {
    pub const fn is_active(&self) -> bool {
        self.active
    }
}

fn steps() -> OpcodeSet {
    UNPREDICTABLE.iter().map(|(opcode, _)| *opcode).collect()
}

impl<T: EvmTypesHost, I: Inspector<T>> Inspector<T> for Observer<I> {
    fn inspector_config(&self) -> InspectorConfig {
        let inner = self.inner.inspector_config();
        if self.active {
            inner.union(InspectorConfig::without_steps().with_steps(steps()))
        } else {
            inner
        }
    }
    fn initialize_interp(&mut self, interp: &mut Interpreter<'_, '_, T>) {
        self.inner.initialize_interp(interp);
    }
    fn step(&mut self, interp: &mut Interpreter<'_, '_, T>) {
        if self.active {
            let opcode = interp.opcode();
            // The EVM may report opcodes requested by other inspectors.
            if UNPREDICTABLE.iter().any(|(op, _)| *op == opcode) {
                // Attribute to the storage context: a proxy, not the
                // implementation it DELEGATECALLs.
                let message = interp.message();
                let (context, code) = (message.destination, message.code_address);
                ACTIVE.with(|active| {
                    if let Some(c) = active.borrow_mut().as_mut() {
                        c.observation.record_opcode(opcode, context, code);
                    }
                });
            }
        }
        self.inner.step(interp);
    }
    fn step_end(&mut self, interp: &mut Interpreter<'_, '_, T>) {
        self.inner.step_end(interp);
    }
    fn log(&mut self, log: &Log, host: &mut T::Host<'_>) {
        self.inner.log(log, host);
    }
    fn call(
        &mut self,
        interp: &mut Interpreter<'_, '_, T>,
        message: &mut Message<T>,
    ) -> Option<MessageResult<T>> {
        self.inner.call(interp, message)
    }
    fn call_end(
        &mut self,
        interp: &mut Interpreter<'_, '_, T>,
        message: &Message<T>,
        result: &mut MessageResult<T>,
    ) {
        self.inner.call_end(interp, message, result);
    }
    fn create(
        &mut self,
        interp: &mut Interpreter<'_, '_, T>,
        message: &mut Message<T>,
    ) -> Option<MessageResult<T>> {
        self.inner.create(interp, message)
    }
    fn create_end(
        &mut self,
        interp: &mut Interpreter<'_, '_, T>,
        message: &Message<T>,
        result: &mut MessageResult<T>,
    ) {
        self.inner.create_end(interp, message, result);
    }
    fn selfdestruct(
        &mut self,
        contract: &Address,
        target: &Address,
        value: &U256,
        host: &mut T::Host<'_>,
    ) {
        self.inner.selfdestruct(contract, target, value, host);
    }
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use alloy_consensus::{TxLegacy, transaction::Recovered};
    use alloy_primitives::{Bytes, TxKind};
    use evm2::{
        BaseEvmTypes, Evm, SpecId,
        bytecode::Bytecode,
        evm::{AccountInfo, InMemoryDB, inspector::NoopInspector},
    };

    pub(crate) const CALLER: Address = Address::repeat_byte(0x33);

    pub(crate) fn evm(db: InMemoryDB) -> Evm<'static, BaseEvmTypes> {
        Evm::new(
            SpecId::OSAKA,
            Default::default(),
            evm2::ethereum::ethereum_tx_registry(SpecId::OSAKA),
            db,
            evm2::precompiles::Precompiles::base(SpecId::OSAKA),
        )
    }

    pub(crate) fn db(contracts: &[(Address, Vec<u8>)]) -> InMemoryDB {
        let mut db = InMemoryDB::default();
        for (address, code) in contracts {
            db.insert_account_info(
                address,
                AccountInfo::empty()
                    .with_nonce(1)
                    .with_code(Bytecode::new_raw(Bytes::from(code.clone()))),
            );
        }
        db.insert_account_info(
            &CALLER,
            AccountInfo::empty().with_balance(U256::from(10u64.pow(18))),
        );
        db
    }

    pub(crate) fn call(to: Address) -> Recovered<evm2::ethereum::TxEnvelope> {
        Recovered::new_unchecked(
            evm2::ethereum::TxEnvelope::Legacy(TxLegacy {
                to: TxKind::Call(to),
                gas_limit: 1_000_000,
                ..Default::default()
            }),
            CALLER,
        )
    }

    /// PUSH1 v PUSH1 k SSTORE for each `(key, value)`, then STOP.
    pub(crate) fn stores(writes: &[(u8, u8)]) -> Vec<u8> {
        let mut code = Vec::new();
        for (key, value) in writes {
            code.extend_from_slice(&[0x60, *value, 0x60, *key, 0x55]);
        }
        code.push(0x00);
        code
    }

    /// Code that DELEGATECALLs `target` with all gas and no data.
    pub(crate) fn delegate(target: Address) -> Vec<u8> {
        let mut code = vec![0x5f, 0x5f, 0x5f, 0x5f, 0x73];
        code.extend_from_slice(target.as_slice());
        code.extend_from_slice(&[0x5a, 0xf4, 0x50, 0x00]);
        code
    }

    #[test]
    fn net_change_ignores_reads_and_set_then_reset_writes() {
        let contract = Address::repeat_byte(0x11);
        // slot 1: 0 -> 7 (changed); slot 2: 0 -> 5 -> 0 (mutex, unchanged);
        // slot 3: read only (SLOAD).
        let mut code = stores(&[(1, 7), (2, 5), (2, 0)]);
        code.pop();
        code.extend_from_slice(&[0x60, 3, 0x54, 0x50, 0x00]);
        let pending = evm(db(&[(contract, code)]))
            .transact(&call(contract))
            .unwrap()
            .detach()
            .pending_state;
        assert_eq!(
            changed_slots(&pending),
            vec![(contract, B256::with_last_byte(1))]
        );
    }

    #[test]
    fn per_transaction_net_changes_feed_the_window() {
        use crate::difficulty::window::{BlockChanges, WarmWindow};
        let contract = Address::repeat_byte(0x12);
        // Every call changes slot 1 and sets/resets the mutex in slot 2.
        let db = db(&[(contract, stores(&[(2, 1), (1, 9), (1, 7), (2, 0)]))]);
        let per_tx: Vec<_> = (0..3)
            .map(|_| {
                changed_slots(
                    &evm(db.clone())
                        .transact(&call(contract))
                        .unwrap()
                        .detach()
                        .pending_state,
                )
            })
            .collect();
        let mut window = WarmWindow::new(10);
        window.insert(BlockChanges::from_transactions(1, B256::ZERO, per_tx, 0));
        assert_eq!(window.count(&(contract, B256::with_last_byte(1))), 3);
        assert_eq!(window.count(&(contract, B256::with_last_byte(2))), 0);
    }

    #[test]
    fn opcodes_are_attributed_to_the_delegating_storage_context() {
        let proxy = Address::repeat_byte(0x21);
        let implementation = Address::repeat_byte(0x22);
        // PREVRANDAO POP COINBASE POP NUMBER POP TIMESTAMP POP STOP
        let body = vec![0x44, 0x50, 0x41, 0x50, 0x43, 0x50, 0x42, 0x50, 0x00];
        let db = db(&[(proxy, delegate(implementation)), (implementation, body)]);
        let expected = evm(db.clone()).transact(&call(proxy)).unwrap().detach();

        let scope = Scope::begin(1);
        let mut observer = observe(NoopInspector::default(), 1);
        assert!(observer.is_active());
        let actual = evm(db)
            .transact_with_inspector(&call(proxy), &mut observer)
            .unwrap()
            .detach();
        record_changes(1, &actual.pending_state);
        let observation = scope.finish();
        assert_eq!(
            actual.result, expected.result,
            "observation does not change execution"
        );
        assert_eq!(
            observation.opcodes,
            BTreeMap::from([
                ((0x41, proxy, implementation), 1),
                ((0x44, proxy, implementation), 1),
            ]),
            "NUMBER and TIMESTAMP are predictable"
        );
        assert!(observation.changed.is_empty());
    }

    #[test]
    fn inactive_or_other_chain_collects_nothing_and_restores_outer_scope() {
        let contract = Address::repeat_byte(0x31);
        let db = db(&[(contract, vec![0x45, 0x50, 0x00])]);
        assert!(!observe(NoopInspector::default(), 1).is_active());
        let outer = Scope::begin(1);
        {
            let inner = Scope::begin(1);
            let mut other_chain = observe(NoopInspector::default(), 2);
            assert!(!other_chain.is_active());
            let _ = evm(db.clone())
                .transact_with_inspector(&call(contract), &mut other_chain)
                .unwrap()
                .detach();
            assert_eq!(inner.finish(), Observation::default());
        }
        let mut observer = observe(NoopInspector::default(), 1);
        let _ = evm(db)
            .transact_with_inspector(&call(contract), &mut observer)
            .unwrap()
            .detach();
        assert_eq!(
            outer.finish().opcodes.into_keys().collect::<Vec<_>>(),
            vec![(0x45, contract, contract)]
        );
        assert!(!active(1));
    }
}

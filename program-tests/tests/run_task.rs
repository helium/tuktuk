//! `run_task_v0` driven against the built program in an in-process SVM.
//!
//! These cover behaviour the TypeScript suite cannot reach: what a crank turner can hand in,
//! and what the program does with a task returned by the program it just ran. The turner and
//! the returning program are both inputs nobody else chooses, so each is exercised directly
//! rather than through a well-behaved client.
//!
//! Requires the program to be built first: `anchor build` in `solana-programs/`, or set
//! `TUKTUK_SO` to a specific artifact.

mod svm;

use anchor_lang::{AccountDeserialize, AccountSerialize, InstructionData, ToAccountMetas};
use solana_sdk::{
    account::Account,
    compute_budget::ComputeBudgetInstruction,
    instruction::{AccountMeta, Instruction},
    pubkey::Pubkey,
    signature::{Keypair, Signer},
    system_program, sysvar,
    transaction::Transaction,
};
use svm::{
    FailedTransactionMetadata, InstructionError, LiteSVM, TransactionError, TransactionMetadata,
};
use tuktuk::state::{
    CompiledInstructionV0, CompiledTransactionV0, TaskV0, TransactionSourceV0, TriggerV0,
    TuktukConfigV0,
};

type SendResult = Result<TransactionMetadata, FailedTransactionMetadata>;

fn so_path() -> String {
    std::env::var("TUKTUK_SO").unwrap_or_else(|_| {
        concat!(
            env!("CARGO_MANIFEST_DIR"),
            "/../solana-programs/target/deploy/tuktuk.so"
        )
        .to_string()
    })
}

fn config_pda() -> (Pubkey, u8) {
    Pubkey::find_program_address(&[b"tuktuk_config"], &tuktuk::ID)
}

fn task_queue_pda(config: &Pubkey, id: u32) -> (Pubkey, u8) {
    Pubkey::find_program_address(
        &[b"task_queue", config.as_ref(), &id.to_le_bytes()],
        &tuktuk::ID,
    )
}

fn name_mapping_pda(config: &Pubkey, name: &str) -> (Pubkey, u8) {
    let hashed = solana_sdk::hash::hash(name.as_bytes()).to_bytes();
    Pubkey::find_program_address(
        &[b"task_queue_name_mapping", config.as_ref(), &hashed],
        &tuktuk::ID,
    )
}

fn queue_authority_pda(task_queue: &Pubkey, authority: &Pubkey) -> (Pubkey, u8) {
    Pubkey::find_program_address(
        &[
            b"task_queue_authority",
            task_queue.as_ref(),
            authority.as_ref(),
        ],
        &tuktuk::ID,
    )
}

fn task_pda(task_queue: &Pubkey, id: u16) -> (Pubkey, u8) {
    Pubkey::find_program_address(
        &[b"task", task_queue.as_ref(), &id.to_le_bytes()],
        &tuktuk::ID,
    )
}

fn lamports(svm: &LiteSVM, key: &Pubkey) -> u64 {
    svm.get_account(key).map(|a| a.lamports).unwrap_or(0)
}

fn task_account_exists(svm: &LiteSVM, key: &Pubkey) -> bool {
    svm.get_account(key)
        .map(|a| a.owner == tuktuk::ID && !a.data.is_empty())
        .unwrap_or(false)
}

fn read_task(svm: &LiteSVM, key: &Pubkey) -> TaskV0 {
    let account = svm.get_account(key).expect("the task account");
    TaskV0::try_deserialize(&mut account.data.as_slice()).expect("deserialize the task")
}

/// The rent of an account, from the size it has on chain.
fn rent_of(svm: &LiteSVM, key: &Pubkey) -> u64 {
    let account = svm.get_account(key).expect("the account");
    svm.minimum_balance_for_rent_exemption(account.data.len())
}

/// The program's own error code, when the failure was one the program named. Asserting on this
/// rather than on "it failed" is what ties a test to the specific refusal it is about -- a run
/// can fail for plenty of reasons that have nothing to do with the guard under test.
fn refusal(result: &SendResult) -> Option<u32> {
    match result {
        Err(e) => match e.err {
            TransactionError::InstructionError(_, InstructionError::Custom(code)) => Some(code),
            _ => None,
        },
        Ok(_) => None,
    }
}

fn code(error: tuktuk::error::ErrorCode) -> Option<u32> {
    Some(u32::from(error))
}

fn send(
    svm: &mut LiteSVM,
    ixs: &[Instruction],
    payer: &Keypair,
    signers: &[&Keypair],
) -> SendResult {
    let blockhash = svm.latest_blockhash();
    let tx = Transaction::new_signed_with_payer(ixs, Some(&payer.pubkey()), signers, blockhash);
    svm.send_transaction(tx)
}

/// A single-instruction compiled transaction with every account read-only, laid out as
/// `[named..., program_id]`.
fn compile_readonly(program_id: Pubkey, named: &[Pubkey], data: Vec<u8>) -> CompiledTransactionV0 {
    let mut accounts: Vec<Pubkey> = named.to_vec();
    let program_id_index = accounts.len() as u8;
    accounts.push(program_id);
    CompiledTransactionV0 {
        num_rw_signers: 0,
        num_ro_signers: 0,
        num_rw: 0,
        accounts,
        instructions: vec![CompiledInstructionV0 {
            program_id_index,
            accounts: (0..named.len() as u8).collect(),
            data,
        }],
        signer_seeds: vec![],
    }
}

/// A task that, when run, hands back `tasks`.
fn returns(tasks: Vec<tuktuk::TaskReturnV0>) -> CompiledTransactionV0 {
    let data = tuktuk::instruction::ReturnTasksV0 {
        args: tuktuk::ReturnTasksArgsV0 { tasks },
    }
    .data();
    compile_readonly(tuktuk::ID, &[system_program::ID], data)
}

/// `returns`, with `padding` bytes after the arguments. The program reads its arguments and
/// stops, so the bytes change nothing but the size, and so the rent, of the task that holds them.
fn returns_padded(tasks: Vec<tuktuk::TaskReturnV0>, padding: usize) -> CompiledTransactionV0 {
    let mut transaction = returns(tasks);
    transaction.instructions[0]
        .data
        .extend(std::iter::repeat_n(0u8, padding));
    transaction
}

fn child(crank_reward: Option<u64>) -> tuktuk::TaskReturnV0 {
    tuktuk::TaskReturnV0 {
        trigger: TriggerV0::Now,
        transaction: TransactionSourceV0::CompiledV0(returns(vec![])),
        crank_reward,
        free_tasks: 0,
        description: "child".to_string(),
    }
}

struct Ctx {
    svm: LiteSVM,
    auth: Keypair,
    task_queue: Pubkey,
}

impl Ctx {
    /// A funded turner, which is a different signer from the queue authority on purpose.
    fn turner(&mut self) -> Keypair {
        let turner = Keypair::new();
        self.svm
            .airdrop(&turner.pubkey(), 1_000_000_000)
            .expect("fund the crank turner");
        turner
    }

    /// A funded payer, which is a different account from the queue authority so that the rent
    /// of a root task is the only thing that moves its balance.
    fn payer(&mut self) -> Keypair {
        let payer = Keypair::new();
        self.svm
            .airdrop(&payer.pubkey(), 1_000_000_000)
            .expect("fund the payer");
        payer
    }

    fn set_unix_timestamp(&mut self, ts: i64) {
        let mut clock = self.svm.clock();
        clock.unix_timestamp = ts;
        self.svm.set_clock(&clock);
    }
}

fn setup(capacity: u16, min_crank_reward: u64, stale_task_age: u32) -> Ctx {
    let mut svm = LiteSVM::new();
    let program = std::fs::read(so_path()).unwrap_or_else(|e| {
        panic!(
            "read {} ({e}). Build the programs first: `anchor build` in solana-programs/, \
             or set TUKTUK_SO.",
            so_path()
        )
    });
    svm.add_program(tuktuk::ID, &program)
        .expect("the tuktuk program loads");

    let auth = Keypair::new();
    svm.airdrop(&auth.pubkey(), 1_000_000_000_000)
        .expect("fund the queue authority");

    // The config is written directly: initializing it goes through an approver this suite has
    // no reason to model.
    let (config, bump_seed) = config_pda();
    let mut data = Vec::new();
    TuktukConfigV0 {
        min_task_queue_id: 0,
        next_task_queue_id: 0,
        authority: auth.pubkey(),
        min_deposit: 0,
        bump_seed,
    }
    .try_serialize(&mut data)
    .expect("serialize the config");
    let rent = svm.minimum_balance_for_rent_exemption(data.len());
    svm.set_account(
        config,
        Account {
            lamports: rent,
            data,
            owner: tuktuk::ID,
            executable: false,
            rent_epoch: 0,
        },
    )
    .expect("write the config");

    let name = "q";
    let (task_queue, _) = task_queue_pda(&config, 0);
    let (task_queue_name_mapping, _) = name_mapping_pda(&config, name);
    let init = Instruction {
        program_id: tuktuk::ID,
        accounts: tuktuk::accounts::InitializeTaskQueueV0 {
            payer: auth.pubkey(),
            tuktuk_config: config,
            update_authority: auth.pubkey(),
            task_queue,
            task_queue_name_mapping,
            system_program: system_program::ID,
        }
        .to_account_metas(None),
        data: tuktuk::instruction::InitializeTaskQueueV0 {
            args: tuktuk::InitializeTaskQueueArgsV0 {
                min_crank_reward,
                name: name.to_string(),
                capacity,
                lookup_tables: vec![],
                stale_task_age,
            },
        }
        .data(),
    };
    send(&mut svm, &[init], &auth, &[&auth]).expect("initialize the task queue");

    let (task_queue_authority, _) = queue_authority_pda(&task_queue, &auth.pubkey());
    let add_authority = Instruction {
        program_id: tuktuk::ID,
        accounts: tuktuk::accounts::AddQueueAuthorityV0 {
            payer: auth.pubkey(),
            update_authority: auth.pubkey(),
            queue_authority: auth.pubkey(),
            task_queue_authority,
            task_queue,
            system_program: system_program::ID,
        }
        .to_account_metas(None),
        data: tuktuk::instruction::AddQueueAuthorityV0.data(),
    };
    send(&mut svm, &[add_authority], &auth, &[&auth]).expect("add the queue authority");

    svm.airdrop(&task_queue, 1_000_000_000)
        .expect("fund the task queue");

    Ctx {
        svm,
        auth,
        task_queue,
    }
}

/// Queue a task, returning whatever the queue instruction did so a caller can assert on it.
fn queue(
    ctx: &mut Ctx,
    id: u16,
    trigger: TriggerV0,
    transaction: CompiledTransactionV0,
    free_tasks: u8,
) -> SendResult {
    queue_source(
        ctx,
        id,
        trigger,
        TransactionSourceV0::CompiledV0(transaction),
        free_tasks,
    )
}

/// Queue a task from any transaction source, which a remote task needs.
fn queue_source(
    ctx: &mut Ctx,
    id: u16,
    trigger: TriggerV0,
    transaction: TransactionSourceV0,
    free_tasks: u8,
) -> SendResult {
    let payer = ctx.auth.insecure_clone();
    queue_paid_by(ctx, &payer, id, trigger, transaction, free_tasks)
}

/// Queue a task whose rent `payer` pays. The queue authority still signs and pays the fee, so
/// the payer's balance moves only by what the task takes from it and gives back.
fn queue_paid_by(
    ctx: &mut Ctx,
    payer: &Keypair,
    id: u16,
    trigger: TriggerV0,
    transaction: TransactionSourceV0,
    free_tasks: u8,
) -> SendResult {
    let (task, _) = task_pda(&ctx.task_queue, id);
    let (task_queue_authority, _) = queue_authority_pda(&ctx.task_queue, &ctx.auth.pubkey());
    let auth = ctx.auth.insecure_clone();
    let ix = Instruction {
        program_id: tuktuk::ID,
        accounts: tuktuk::accounts::QueueTaskV0 {
            payer: payer.pubkey(),
            queue_authority: auth.pubkey(),
            task_queue_authority,
            task_queue: ctx.task_queue,
            task,
            system_program: system_program::ID,
        }
        .to_account_metas(None),
        data: tuktuk::instruction::QueueTaskV0 {
            args: tuktuk::QueueTaskArgsV0 {
                id,
                trigger,
                transaction,
                crank_reward: None,
                free_tasks,
                description: "t".to_string(),
            },
        }
        .data(),
    };
    send(&mut ctx.svm, &[ix], &auth, &[&auth, payer])
}

/// Run `task` as `turner`, pairing `free_task_ids` with `free_task_accounts`. The two are
/// passed separately because a turner chooses both and they need not agree.
fn run_task(
    ctx: &mut Ctx,
    task_id: u16,
    turner: &Keypair,
    free_task_ids: Vec<u16>,
    free_task_accounts: Vec<Pubkey>,
) -> SendResult {
    let named = vec![
        AccountMeta::new_readonly(system_program::ID, false),
        AccountMeta::new_readonly(tuktuk::ID, false),
    ];
    run_task_named(
        ctx,
        task_id,
        turner,
        named,
        free_task_ids,
        free_task_accounts,
    )
}

/// `run_task` where the caller states the queued transaction's own accounts, which a task
/// naming anything other than `[system_program, tuktuk]` needs.
fn run_task_named(
    ctx: &mut Ctx,
    task_id: u16,
    turner: &Keypair,
    named: Vec<AccountMeta>,
    free_task_ids: Vec<u16>,
    free_task_accounts: Vec<Pubkey>,
) -> SendResult {
    let ix = run_task_instruction(
        ctx,
        task_id,
        turner,
        named,
        free_task_ids,
        free_task_accounts,
    );
    send(&mut ctx.svm, &[ix], turner, &[turner])
}

fn run_task_instruction(
    ctx: &Ctx,
    task_id: u16,
    turner: &Keypair,
    named: Vec<AccountMeta>,
    free_task_ids: Vec<u16>,
    free_task_accounts: Vec<Pubkey>,
) -> Instruction {
    let (task, _) = task_pda(&ctx.task_queue, task_id);
    // What a crank turner passes: the rent refund the task holds. A run of a task that does not
    // exist fails whatever is passed here.
    let rent_refund = if task_account_exists(&ctx.svm, &task) {
        read_task(&ctx.svm, &task).rent_refund
    } else {
        ctx.auth.pubkey()
    };
    // The named accounts of the queued transaction, then the free-task accounts.
    let mut metas = tuktuk::accounts::RunTaskV0 {
        crank_turner: turner.pubkey(),
        rent_refund,
        task_queue: ctx.task_queue,
        task,
        system_program: system_program::ID,
        sysvar_instructions: sysvar::instructions::ID,
    }
    .to_account_metas(None);
    metas.extend(named);
    metas.extend(
        free_task_accounts
            .iter()
            .map(|a| AccountMeta::new(*a, false)),
    );

    Instruction {
        program_id: tuktuk::ID,
        accounts: metas,
        data: tuktuk::instruction::RunTaskV0 {
            args: tuktuk::RunTaskArgsV0 { free_task_ids },
        }
        .data(),
    }
}

/// Load one of the fixture programs built alongside tuktuk into the SVM.
fn add_fixture(ctx: &mut Ctx, program_id: Pubkey, file: &str) {
    let artifact = std::path::Path::new(&so_path())
        .parent()
        .expect("the built program has a directory")
        .join(file);
    let program = std::fs::read(&artifact).unwrap_or_else(|e| {
        panic!("read {artifact:?} ({e}); run `anchor build` in solana-programs/")
    });
    ctx.svm
        .add_program(program_id, &program)
        .expect("the program loads");
}

/// Queue a task that hands one child back through an account the returning program owns, the
/// child carrying `payload_len` bytes. Returns the accounts that task names.
fn queue_returning_task(
    ctx: &mut Ctx,
    payload_len: u32,
    free_tasks: u8,
    names: Vec<u8>,
) -> Vec<AccountMeta> {
    let payer = ctx.auth.insecure_clone();
    queue_returning_task_paid_by(ctx, &payer, payload_len, free_tasks, names)
}

/// `queue_returning_task` whose rent `payer` pays.
fn queue_returning_task_paid_by(
    ctx: &mut Ctx,
    payer: &Keypair,
    payload_len: u32,
    free_tasks: u8,
    names: Vec<u8>,
) -> Vec<AccountMeta> {
    add_fixture(ctx, return_example::ID, "return_example.so");

    let (queue_authority, _) =
        Pubkey::find_program_address(&[b"queue_authority"], &return_example::ID);
    let (task_return_account, _) =
        Pubkey::find_program_address(&[b"task_return_account"], &return_example::ID);
    ctx.svm
        .airdrop(&queue_authority, 10_000_000_000)
        .expect("fund the account the return is written from");

    let transaction = CompiledTransactionV0 {
        num_rw_signers: 0,
        num_ro_signers: 0,
        num_rw: 2,
        accounts: vec![
            queue_authority,
            task_return_account,
            system_program::ID,
            return_example::ID,
        ],
        instructions: vec![CompiledInstructionV0 {
            program_id_index: 3,
            accounts: names,
            data: return_example::instruction::ReturnTaskWithPayload { payload_len }.data(),
        }],
        signer_seeds: vec![],
    };
    queue_paid_by(
        ctx,
        payer,
        0,
        TriggerV0::Now,
        TransactionSourceV0::CompiledV0(transaction),
        free_tasks,
    )
    .expect("queue the parent");

    vec![
        AccountMeta::new(queue_authority, false),
        AccountMeta::new(task_return_account, false),
        AccountMeta::new_readonly(system_program::ID, false),
        AccountMeta::new_readonly(return_example::ID, false),
    ]
}

#[test]
fn a_returned_tasks_account_is_read_once_however_often_it_is_named() {
    let mut ctx = setup(100, 10_000, 100_000);
    let named = queue_returning_task(&mut ctx, 32, 3, vec![0, 1, 2]);

    let turner = ctx.turner();
    let (first, _) = task_pda(&ctx.task_queue, 1);
    let (second, _) = task_pda(&ctx.task_queue, 2);

    // The turner supplies one free task per id, and puts the account the child was returned in
    // where the third free task would go.
    let (returned_in, _) =
        Pubkey::find_program_address(&[b"task_return_account"], &return_example::ID);
    let queue_before = lamports(&ctx.svm, &ctx.task_queue);
    let result = run_task_named(
        &mut ctx,
        0,
        &turner,
        named,
        vec![1, 2, 3],
        vec![first, second, returned_in],
    );
    assert!(
        result.is_ok(),
        "run failed: {:?}",
        result.err().map(|e| e.err)
    );

    assert!(
        task_account_exists(&ctx.svm, &first),
        "the returned child should have been created"
    );
    assert!(
        !task_account_exists(&ctx.svm, &second),
        "one child was returned, so only one should exist"
    );
    // The queue funds the rent and the reward of each child it creates, so a child read twice
    // would cost it more than the one child holds.
    let spent = queue_before as i64 - lamports(&ctx.svm, &ctx.task_queue) as i64;
    let child = lamports(&ctx.svm, &first) as i64;
    assert!(
        spent <= child,
        "the queue paid {spent} lamports, which is more than the {child} one child holds"
    );
}

/// A tasks account is read out of the accounts the returning instruction was given. The free
/// tasks a run also holds are the crank turner's to choose, so a program naming one of those
/// names an account the turner supplied rather than one of its own.
#[test]
fn a_tasks_account_the_instruction_did_not_name_is_not_read() {
    let mut ctx = setup(100, 10_000, 100_000);
    let turner = ctx.turner();
    let (returned_in, _) =
        Pubkey::find_program_address(&[b"task_return_account"], &return_example::ID);

    // A first run to write the tasks account, which is what the second run names.
    let named = queue_returning_task(&mut ctx, 32, 1, vec![0, 1, 2]);
    let (first_child, _) = task_pda(&ctx.task_queue, 1);
    run_task_named(&mut ctx, 0, &turner, named, vec![1], vec![first_child])
        .expect("run the parent that writes the tasks account");
    assert!(
        task_account_exists(&ctx.svm, &first_child),
        "the first run should have created its child"
    );
    // The run below is about a tasks account holding a task, so this pins that it holds one.
    assert!(
        ctx.svm
            .get_account(&returned_in)
            .is_some_and(|a| a.owner == return_example::ID && !a.data.is_empty()),
        "the first run should have left a task in the tasks account"
    );

    // A second parent whose instruction names only the system program, and whose program hands
    // back the tasks account anyway.
    let transaction = CompiledTransactionV0 {
        num_rw_signers: 0,
        num_ro_signers: 0,
        num_rw: 0,
        accounts: vec![system_program::ID, return_example::ID],
        instructions: vec![CompiledInstructionV0 {
            program_id_index: 1,
            accounts: vec![0],
            data: return_example::instruction::ReturnTasksAccountWithoutNamingIt.data(),
        }],
        signer_seeds: vec![],
    };
    queue(&mut ctx, 3, TriggerV0::Now, transaction, 2).expect("queue the second parent");

    // Two free tasks: the one a child would be created in, and the tasks account behind it. The
    // second is never consumed, since reading it is what this asserts does not happen.
    let (second_child, _) = task_pda(&ctx.task_queue, 4);
    let result = run_task_named(
        &mut ctx,
        3,
        &turner,
        vec![
            AccountMeta::new_readonly(system_program::ID, false),
            AccountMeta::new_readonly(return_example::ID, false),
        ],
        vec![4, 5],
        vec![second_child, returned_in],
    );
    assert!(
        result.is_ok(),
        "run failed: {:?}",
        result.err().map(|e| e.err)
    );

    assert!(
        !task_account_exists(&ctx.svm, &second_child),
        "the tasks account reached this run only as a free-task account, so nothing should have \
         been queued out of it"
    );
}

/// Queue a task whose instruction is `return_example::call_then_return_nothing`, invoking
/// `cpi_example` with `nested_data` and returning nothing of its own.
fn queue_nested_returning_task(ctx: &mut Ctx, id: u16, nested_data: Vec<u8>, free_tasks: u8) {
    add_fixture(ctx, return_example::ID, "return_example.so");
    add_fixture(ctx, cpi_example::ID, "cpi_example.so");

    let transaction = compile_readonly(
        return_example::ID,
        &[system_program::ID, cpi_example::ID],
        return_example::instruction::CallThenReturnNothing { data: nested_data }.data(),
    );
    queue(ctx, id, TriggerV0::Now, transaction, free_tasks).expect("queue the task");
}

fn nested_accounts() -> Vec<AccountMeta> {
    vec![
        AccountMeta::new_readonly(system_program::ID, false),
        AccountMeta::new_readonly(cpi_example::ID, false),
        AccountMeta::new_readonly(return_example::ID, false),
    ]
}

#[test]
fn a_nested_calls_return_data_is_not_read_as_a_task_return() {
    let mut ctx = setup(100, 10_000, 100_000);
    // cpi_example returns a bool, so the slot the run reads holds one byte set by a program the
    // run did not invoke.
    queue_nested_returning_task(
        &mut ctx,
        0,
        cpi_example::instruction::ReturnNonTaskData.data(),
        0,
    );

    let turner = ctx.turner();
    let (task, _) = task_pda(&ctx.task_queue, 0);
    let queue_before = lamports(&ctx.svm, &ctx.task_queue);
    let result = run_task_named(&mut ctx, 0, &turner, nested_accounts(), vec![], vec![]);

    assert!(
        result.is_ok(),
        "a nested call's return data should not fail the run: {:?}",
        result.err().map(|e| e.err)
    );
    assert!(
        !task_account_exists(&ctx.svm, &task),
        "the task should have been closed by the run"
    );
    assert_eq!(
        lamports(&ctx.svm, &ctx.task_queue),
        queue_before,
        "no child was funded, so the queue should have spent nothing"
    );
}

#[test]
fn a_nested_calls_task_return_is_not_queued() {
    let mut ctx = setup(100, 10_000, 100_000);
    // cpi_example hands back a real child. It is not the program the run invoked, so the child
    // is not the run's to create even though the bytes deserialize.
    queue_nested_returning_task(
        &mut ctx,
        0,
        cpi_example::instruction::ReturnTask {
            args: cpi_example::ReturnTaskArgsV0 { crank_reward: None },
        }
        .data(),
        1,
    );

    let turner = ctx.turner();
    // A free task id and its account are supplied, so the only thing between the returned child
    // and a task account is the check this asserts.
    let (child, _) = task_pda(&ctx.task_queue, 1);
    let queue_before = lamports(&ctx.svm, &ctx.task_queue);
    let result = run_task_named(
        &mut ctx,
        0,
        &turner,
        nested_accounts(),
        vec![1],
        vec![child],
    );

    assert!(
        result.is_ok(),
        "run failed: {:?}",
        result.err().map(|e| e.err)
    );
    assert!(
        !task_account_exists(&ctx.svm, &child),
        "a child named by a program the run did not invoke should not be created"
    );
    assert_eq!(
        lamports(&ctx.svm, &ctx.task_queue),
        queue_before,
        "no child was created, so the queue should have spent nothing"
    );
}

#[test]
fn a_programs_own_return_data_that_is_not_a_task_return_fails_the_run() {
    let mut ctx = setup(100, 10_000, 100_000);
    add_fixture(&mut ctx, return_example::ID, "return_example.so");

    // The invoked program returns the bool itself, so the slot is its own and one byte cannot be
    // read as a task return.
    let transaction = compile_readonly(
        return_example::ID,
        &[system_program::ID],
        return_example::instruction::ReturnNonTaskData.data(),
    );
    queue(&mut ctx, 0, TriggerV0::Now, transaction, 0).expect("queue the task");

    let turner = ctx.turner();
    let (task, _) = task_pda(&ctx.task_queue, 0);
    let result = run_task_named(
        &mut ctx,
        0,
        &turner,
        vec![
            AccountMeta::new_readonly(system_program::ID, false),
            AccountMeta::new_readonly(return_example::ID, false),
        ],
        vec![],
        vec![],
    );

    assert!(
        result.is_err(),
        "the invoked program's own unreadable return data should fail the run"
    );
    assert!(
        task_account_exists(&ctx.svm, &task),
        "a failed run leaves the task queued"
    );
}

#[test]
fn a_task_return_followed_by_trailing_bytes_fails_the_run() {
    let mut ctx = setup(100, 10_000, 100_000);
    add_fixture(&mut ctx, return_example::ID, "return_example.so");

    // An empty task return is eight zero bytes. Anything after them is not part of the value, so
    // these bytes are a task return only if the read stops before reaching the end of the slot.
    let mut data = vec![0u8; 8];
    data.extend_from_slice(&[0xff; 16]);

    let transaction = compile_readonly(
        return_example::ID,
        &[system_program::ID],
        return_example::instruction::SetRawReturnData { data }.data(),
    );
    queue(&mut ctx, 0, TriggerV0::Now, transaction, 0).expect("queue the task");

    let turner = ctx.turner();
    let (task, _) = task_pda(&ctx.task_queue, 0);
    let result = run_task_named(
        &mut ctx,
        0,
        &turner,
        vec![
            AccountMeta::new_readonly(system_program::ID, false),
            AccountMeta::new_readonly(return_example::ID, false),
        ],
        vec![],
        vec![],
    );

    assert!(
        result.is_err(),
        "a value the run only reaches by stopping short of the slot's end is not a task return"
    );
    assert!(
        task_account_exists(&ctx.svm, &task),
        "a failed run leaves the task queued"
    );
}

/// Queue a task whose instruction is `cpi_example::return_task`, invoked directly so the child
/// it names is the run's to create, declaring `free_tasks` children.
fn queue_child_returning_task(ctx: &mut Ctx, id: u16, free_tasks: u8) {
    add_fixture(ctx, cpi_example::ID, "cpi_example.so");

    let transaction = compile_readonly(
        cpi_example::ID,
        &[system_program::ID],
        cpi_example::instruction::ReturnTask {
            args: cpi_example::ReturnTaskArgsV0 { crank_reward: None },
        }
        .data(),
    );
    queue(ctx, id, TriggerV0::Now, transaction, free_tasks).expect("queue the task");
}

fn child_returning_accounts() -> Vec<AccountMeta> {
    vec![
        AccountMeta::new_readonly(system_program::ID, false),
        AccountMeta::new_readonly(cpi_example::ID, false),
    ]
}

#[test]
fn a_child_returned_beyond_the_declared_count_fails_the_run() {
    let mut ctx = setup(100, 10_000, 100_000);
    // The task declares no children, so there is no id for the one its program names.
    queue_child_returning_task(&mut ctx, 0, 0);

    let turner = ctx.turner();
    let (task, _) = task_pda(&ctx.task_queue, 0);
    let result = run_task_named(
        &mut ctx,
        0,
        &turner,
        child_returning_accounts(),
        vec![],
        vec![],
    );

    assert_eq!(
        refusal(&result),
        code(tuktuk::error::ErrorCode::TooManyReturnedTasks),
        "a child the task reserved no room for should fail the run rather than be dropped"
    );
    assert!(
        task_account_exists(&ctx.svm, &task),
        "a failed run leaves the task queued"
    );
}

#[test]
fn a_free_task_id_already_in_use_fails_the_run() {
    let mut ctx = setup(100, 10_000, 100_000);
    queue_child_returning_task(&mut ctx, 0, 1);
    // Id 1's account is the one the child would be written into, and it already holds a task.
    queue_child_returning_task(&mut ctx, 1, 0);

    let turner = ctx.turner();
    let (task, _) = task_pda(&ctx.task_queue, 0);
    let (occupied, _) = task_pda(&ctx.task_queue, 1);
    assert!(
        task_account_exists(&ctx.svm, &occupied),
        "the fixture needs id 1 already in use"
    );

    let result = run_task_named(
        &mut ctx,
        0,
        &turner,
        child_returning_accounts(),
        vec![1],
        vec![occupied],
    );

    // The bitmap already marks id 1 as in use, and that is refused before the account behind it
    // is read -- so `FreeTaskAccountNotEmpty` guards only the inverse state, an occupied account
    // whose bit is clear, which no path produces.
    assert_eq!(
        refusal(&result),
        code(tuktuk::error::ErrorCode::TaskIdAlreadyInUse),
        "a free-task id the queue already records as in use should fail the run"
    );
    assert!(
        task_account_exists(&ctx.svm, &task),
        "a failed run leaves the task queued"
    );
}

#[test]
fn a_matching_free_task_account_creates_the_child() {
    let mut ctx = setup(100, 10_000, 100_000);
    let _ = queue(&mut ctx, 0, TriggerV0::Now, returns(vec![child(None)]), 1)
        .expect("queue the parent");

    let turner = ctx.turner();
    let (child_task, _) = task_pda(&ctx.task_queue, 1);
    let result = run_task(&mut ctx, 0, &turner, vec![1], vec![child_task]);

    assert!(
        result.is_ok(),
        "run failed: {:?}",
        result.err().map(|e| e.err)
    );
    assert!(
        task_account_exists(&ctx.svm, &child_task),
        "the returned child should have been created at id 1"
    );
}

#[test]
fn a_free_task_account_that_does_not_match_its_id_fails_the_run() {
    let mut ctx = setup(100, 10_000, 100_000);
    let _ = queue(&mut ctx, 0, TriggerV0::Now, returns(vec![child(None)]), 1)
        .expect("queue the parent");

    let turner = ctx.turner();
    let (intended, _) = task_pda(&ctx.task_queue, 1);
    let (mismatched, _) = task_pda(&ctx.task_queue, 2);

    // The id list and the account list are the same length, so only the pairing is wrong.
    let result = run_task(&mut ctx, 0, &turner, vec![1], vec![mismatched]);

    assert_eq!(
        refusal(&result),
        code(tuktuk::error::ErrorCode::InvalidTaskPDA),
        "expected the mismatched free-task account to be refused by name, got {:?}",
        result.as_ref().err().map(|e| &e.err)
    );
    assert!(
        !task_account_exists(&ctx.svm, &intended) && !task_account_exists(&ctx.svm, &mismatched),
        "no task account should have been created"
    );
}

#[test]
fn fewer_free_task_accounts_than_ids_is_refused() {
    let mut ctx = setup(100, 10_000, 100_000);
    let _ = queue(&mut ctx, 0, TriggerV0::Now, returns(vec![child(None)]), 1)
        .expect("queue the parent");

    let turner = ctx.turner();
    let (child_task, _) = task_pda(&ctx.task_queue, 1);

    // An id to consume, and no account to pair it with.
    let result = run_task(&mut ctx, 0, &turner, vec![1], vec![]);

    // Named, so this pins the count check rather than passing on any failure at all.
    assert_eq!(
        refusal(&result),
        code(tuktuk::error::ErrorCode::MismatchedFreeTaskCounts),
        "expected the account count to be refused, got {:?}",
        result.as_ref().err().map(|e| &e.err)
    );
    assert!(
        !task_account_exists(&ctx.svm, &child_task),
        "no task account should have been created"
    );
}

#[test]
fn free_tasks_just_under_the_u8_limit_is_accepted() {
    let mut ctx = setup(300, 10_000, 100_000);
    let result = queue(&mut ctx, 0, TriggerV0::Now, returns(vec![]), 254);
    assert!(
        result.is_ok(),
        "free_tasks=254 on a capacity-300 queue should be accepted: {:?}",
        result.err().map(|e| e.err)
    );
}

#[test]
fn free_tasks_at_the_u8_limit_is_accepted() {
    // 255 is a legitimate declaration on a queue with room for it, and adding one to it has to
    // happen in a type that can hold the result.
    let mut ctx = setup(300, 10_000, 100_000);
    let result = queue(&mut ctx, 0, TriggerV0::Now, returns(vec![]), 255);
    assert!(
        result.is_ok(),
        "free_tasks=255 on a capacity-300 queue should be accepted: {:?}",
        result.err().map(|e| e.err)
    );
}

#[test]
fn a_returned_reward_above_the_queue_minimum_fails_the_run() {
    let min_crank_reward = 10_000u64;
    let mut ctx = setup(100, min_crank_reward, 100_000);
    let inflated = 100_000_000u64;
    let _ = queue(
        &mut ctx,
        0,
        TriggerV0::Now,
        returns(vec![child(Some(inflated))]),
        1,
    )
    .expect("queue the parent");

    let turner = ctx.turner();
    let (child_task, _) = task_pda(&ctx.task_queue, 1);
    let before = lamports(&ctx.svm, &ctx.task_queue);
    let result = run_task(&mut ctx, 0, &turner, vec![1], vec![child_task]);
    assert_eq!(
        refusal(&result),
        code(tuktuk::error::ErrorCode::CrankRewardExceedsMax),
        "expected the inflated reward to fail the run, got {:?}",
        result.as_ref().err().map(|e| &e.err)
    );
    let spent = before as i64 - lamports(&ctx.svm, &ctx.task_queue) as i64;

    assert!(
        !task_account_exists(&ctx.svm, &child_task),
        "a child whose reward exceeds the queue minimum should not be created"
    );
    assert!(
        spent == 0,
        "the queue paid {spent} lamports for a child it did not create \
         (returned reward {inflated}, queue minimum {min_crank_reward})"
    );
}

/// Ask the queue's update authority to set `stale_task_age`.
fn set_stale_task_age(ctx: &Ctx, stale_task_age: u32) -> Instruction {
    Instruction {
        program_id: tuktuk::ID,
        accounts: tuktuk::accounts::UpdateTaskQueueV0 {
            payer: ctx.auth.pubkey(),
            update_authority: ctx.auth.pubkey(),
            task_queue: ctx.task_queue,
            system_program: system_program::ID,
        }
        .to_account_metas(None),
        data: tuktuk::instruction::UpdateTaskQueueV0 {
            args: tuktuk::UpdateTaskQueueArgsV0 {
                min_crank_reward: None,
                capacity: None,
                lookup_tables: None,
                update_authority: None,
                stale_task_age: Some(stale_task_age),
            },
        }
        .data(),
    }
}

#[test]
fn stale_task_age_cannot_be_lowered_on_an_empty_queue() {
    // stale_task_age may only increase, whether or not the queue holds tasks.
    let mut ctx = setup(100, 10_000, 1_000_000);
    let auth = ctx.auth.insecure_clone();

    let lower = set_stale_task_age(&ctx, 0);
    let lowered = send(&mut ctx.svm, &[lower], &auth, &[&auth]);

    assert_eq!(
        refusal(&lowered),
        code(tuktuk::error::ErrorCode::StaleTaskAgeCannotDecrease),
        "lowering stale_task_age on an empty queue should be refused: {:?}",
        lowered.as_ref().err().map(|e| &e.err)
    );
    assert_eq!(
        code(tuktuk::error::ErrorCode::StaleTaskAgeCannotDecrease),
        Some(6031),
        "the refusal should keep the code that callers already know"
    );
}

#[test]
fn a_task_whose_exists_bit_is_clear_does_not_run() {
    let mut ctx = setup(100, 10_000, 100_000);
    let _ = queue(&mut ctx, 0, TriggerV0::Now, returns(vec![]), 0).expect("queue the task");

    // Clear the task's exists bit, so the queue no longer records the task as queued.
    let mut account = ctx
        .svm
        .get_account(&ctx.task_queue)
        .expect("the task queue account");
    account.data[tuktuk::state::TaskQueueDataWrapper::BITMAP_OFFSET] &= !1;
    ctx.svm
        .set_account(ctx.task_queue, account)
        .expect("write the task queue");

    let turner = ctx.turner();
    let result = run_task(&mut ctx, 0, &turner, vec![], vec![]);

    assert_eq!(
        refusal(&result),
        code(tuktuk::error::ErrorCode::TaskNotQueued),
        "a task the queue does not record as queued should not run: {:?}",
        result.as_ref().err().map(|e| &e.err)
    );
    assert_eq!(
        code(tuktuk::error::ErrorCode::TaskNotQueued),
        Some(6032),
        "the refusal should keep the code that callers already know"
    );
    let (task, _) = task_pda(&ctx.task_queue, 0);
    assert!(
        task_account_exists(&ctx.svm, &task),
        "a refused run should leave the task account in place"
    );
}

#[test]
fn a_task_whose_id_is_not_below_the_capacity_does_not_run() {
    let capacity = 100u16;
    let mut ctx = setup(capacity, 10_000, 100_000);

    // The program does not queue a task at this id, so the task account is written directly.
    let (task, bump_seed) = task_pda(&ctx.task_queue, capacity);
    let mut data = Vec::new();
    TaskV0 {
        task_queue: ctx.task_queue,
        rent_amount: 0,
        crank_reward: 0,
        id: capacity,
        trigger: TriggerV0::Now,
        rent_refund: ctx.auth.pubkey(),
        transaction: TransactionSourceV0::CompiledV0(returns(vec![])),
        queued_at: 0,
        bump_seed,
        free_tasks: 0,
        description: "t".to_string(),
    }
    .try_serialize(&mut data)
    .expect("serialize the task");
    let rent = ctx.svm.minimum_balance_for_rent_exemption(data.len());
    ctx.svm
        .set_account(
            task,
            Account {
                lamports: rent,
                data,
                owner: tuktuk::ID,
                executable: false,
                rent_epoch: 0,
            },
        )
        .expect("write the task");

    let turner = ctx.turner();
    let result = run_task(&mut ctx, capacity, &turner, vec![], vec![]);

    assert_eq!(
        refusal(&result),
        code(tuktuk::error::ErrorCode::InvalidTaskId),
        "a task id at the queue capacity should not run: {:?}",
        result.as_ref().err().map(|e| &e.err)
    );
    assert_eq!(
        code(tuktuk::error::ErrorCode::InvalidTaskId),
        Some(6014),
        "InvalidTaskId should keep its number, 6014"
    );
    assert!(
        task_account_exists(&ctx.svm, &task),
        "a refused run should leave the task account in place"
    );
}

#[test]
fn a_run_by_cpi_is_refused() {
    let mut ctx = setup(100, 10_000, 100_000);
    let (task, _) = task_pda(&ctx.task_queue, 0);

    // Task 0 runs itself: its transaction is one run_task_v0 on task 0, signed by a custom PDA of
    // the queue, so the inner run reaches the program as a CPI.
    let seed = b"test".to_vec();
    let (crank_signer, signer_bump) =
        Pubkey::find_program_address(&[b"custom", ctx.task_queue.as_ref(), &seed], &tuktuk::ID);
    let inner = tuktuk::accounts::RunTaskV0 {
        crank_turner: crank_signer,
        rent_refund: ctx.auth.pubkey(),
        task_queue: ctx.task_queue,
        task,
        system_program: system_program::ID,
        sysvar_instructions: sysvar::instructions::ID,
    }
    .to_account_metas(None);
    let mut accounts: Vec<Pubkey> = inner.iter().map(|m| m.pubkey).collect();
    let program_id_index = accounts.len() as u8;
    accounts.push(tuktuk::ID);
    let transaction = CompiledTransactionV0 {
        num_rw_signers: 1,
        num_ro_signers: 0,
        num_rw: 3,
        accounts,
        instructions: vec![CompiledInstructionV0 {
            program_id_index,
            accounts: (0..program_id_index).collect(),
            data: tuktuk::instruction::RunTaskV0 {
                args: tuktuk::RunTaskArgsV0 {
                    free_task_ids: vec![],
                },
            }
            .data(),
        }],
        signer_seeds: vec![vec![seed, vec![signer_bump]]],
    };
    let _ = queue(&mut ctx, 0, TriggerV0::Now, transaction, 0).expect("queue the task");

    let turner = ctx.turner();
    let mut named: Vec<AccountMeta> = inner
        .into_iter()
        .map(|m| AccountMeta {
            is_signer: false,
            ..m
        })
        .collect();
    named.push(AccountMeta::new_readonly(tuktuk::ID, false));
    let result = run_task_named(&mut ctx, 0, &turner, named, vec![], vec![]);

    assert_eq!(
        refusal(&result),
        code(tuktuk::error::ErrorCode::MustBeTopLevel),
        "a run reached by CPI should be refused: {:?}",
        result.as_ref().err().map(|e| &e.err)
    );
    assert_eq!(
        code(tuktuk::error::ErrorCode::MustBeTopLevel),
        Some(6034),
        "error codes are append-only and callers match a code by its number, so MustBeTopLevel \
         stays 6034, after the codes 6000 to 6033"
    );
    assert!(
        task_account_exists(&ctx.svm, &task),
        "a refused run should leave the task account in place"
    );
}

#[test]
fn stale_task_age_can_be_raised_on_a_queue_holding_tasks() {
    // The floor is the value a task was queued under, so moving away from it stays allowed. A
    // queue that has ever held a task would otherwise be stuck at its first value for good.
    let mut ctx = setup(100, 10_000, 1_000_000);
    ctx.set_unix_timestamp(100_000);

    let _ = queue(
        &mut ctx,
        0,
        TriggerV0::Timestamp(99_900),
        returns(vec![child(None)]),
        1,
    )
    .expect("queue the parent");

    let auth = ctx.auth.insecure_clone();
    let raise = set_stale_task_age(&ctx, 2_000_000);
    let raised = send(&mut ctx.svm, &[raise], &auth, &[&auth]);
    assert!(
        raised.is_ok(),
        "raising stale_task_age on a live queue should be allowed: {:?}",
        raised.as_ref().err().map(|e| &e.err)
    );

    // The stored field, rather than a later run that would pass at either value.
    let account = ctx
        .svm
        .get_account(&ctx.task_queue)
        .expect("the task queue account");
    let queue_acc = tuktuk::state::TaskQueueV0::try_deserialize(&mut account.data.as_slice())
        .expect("deserialize the task queue");
    assert_eq!(queue_acc.stale_task_age, 2_000_000);
}

#[test]
fn stale_task_age_cannot_be_lowered() {
    let mut ctx = setup(100, 10_000, 1_000_000);
    ctx.set_unix_timestamp(100_000);

    // A task already queued against the current age.
    let _ = queue(
        &mut ctx,
        0,
        TriggerV0::Timestamp(99_900),
        returns(vec![child(None)]),
        1,
    )
    .expect("queue the parent");

    let auth = ctx.auth.insecure_clone();
    let lower = set_stale_task_age(&ctx, 0);
    let lowered = send(&mut ctx.svm, &[lower], &auth, &[&auth]);
    assert_eq!(
        refusal(&lowered),
        code(tuktuk::error::ErrorCode::StaleTaskAgeCannotDecrease),
        "expected lowering stale_task_age to be refused by name, got {:?}",
        lowered.as_ref().err().map(|e| &e.err)
    );

    // The queued task still runs and still creates its child.
    let turner = ctx.turner();
    let (child_task, _) = task_pda(&ctx.task_queue, 1);
    let result = run_task(&mut ctx, 0, &turner, vec![1], vec![child_task]);
    assert!(
        result.is_ok(),
        "run failed: {:?}",
        result.err().map(|e| e.err)
    );
    assert!(
        task_account_exists(&ctx.svm, &child_task),
        "the task should have run rather than been treated as stale"
    );
}

#[test]
fn an_account_index_outside_the_provided_accounts_is_refused() {
    let mut ctx = setup(100, 10_000, 1_000_000);
    let transaction = CompiledTransactionV0 {
        num_rw_signers: 0,
        num_ro_signers: 0,
        num_rw: 0,
        accounts: vec![system_program::ID, tuktuk::ID],
        instructions: vec![CompiledInstructionV0 {
            program_id_index: 1,
            // Two accounts are provided, so index 9 names none of them.
            accounts: vec![9],
            data: vec![],
        }],
        signer_seeds: vec![],
    };
    let _ = queue(&mut ctx, 0, TriggerV0::Now, transaction, 0).expect("queue the task");

    let turner = ctx.turner();
    let result = run_task(&mut ctx, 0, &turner, vec![], vec![]);

    assert_eq!(
        refusal(&result),
        code(tuktuk::error::ErrorCode::InvalidAccountIndex),
        "expected the out-of-range index to be refused by name, got {:?}",
        result.as_ref().err().map(|e| &e.err)
    );
}

#[test]
fn a_program_id_index_outside_the_provided_accounts_is_refused() {
    let mut ctx = setup(100, 10_000, 1_000_000);
    let transaction = CompiledTransactionV0 {
        num_rw_signers: 0,
        num_ro_signers: 0,
        num_rw: 0,
        accounts: vec![system_program::ID, tuktuk::ID],
        instructions: vec![CompiledInstructionV0 {
            program_id_index: 9,
            // The accounts resolve, so the run reaches the program the instruction names.
            accounts: vec![0],
            data: vec![],
        }],
        signer_seeds: vec![],
    };
    let _ = queue(&mut ctx, 0, TriggerV0::Now, transaction, 0).expect("queue the task");

    let turner = ctx.turner();
    let result = run_task(&mut ctx, 0, &turner, vec![], vec![]);

    assert_eq!(
        refusal(&result),
        code(tuktuk::error::ErrorCode::InvalidAccountIndex),
        "expected the program id index to be refused by name, got {:?}",
        result.as_ref().err().map(|e| &e.err)
    );
}

#[test]
fn a_remote_task_run_first_in_its_transaction_is_refused() {
    // A remote task is verified against a signature carried by the instruction before it, so
    // there has to be one. The crank turner composes the transaction and chooses the position.
    let mut ctx = setup(100, 10_000, 1_000_000);
    let _ = queue_source(
        &mut ctx,
        0,
        TriggerV0::Now,
        TransactionSourceV0::RemoteV0 {
            url: "https://example.invalid/task".to_string(),
            signer: Pubkey::new_unique(),
        },
        0,
    )
    .expect("queue the task");

    let turner = ctx.turner();
    let result = run_task(&mut ctx, 0, &turner, vec![], vec![]);

    assert_eq!(
        refusal(&result),
        code(tuktuk::error::ErrorCode::MalformedRemoteTransaction),
        "expected a remote task with nothing before it to be refused by name, got {:?}",
        result.as_ref().err().map(|e| &e.err)
    );
}

#[test]
fn a_signer_seed_over_the_length_limit_is_refused() {
    let mut ctx = setup(100, 10_000, 1_000_000);
    let transaction = CompiledTransactionV0 {
        num_rw_signers: 0,
        num_ro_signers: 0,
        num_rw: 0,
        accounts: vec![system_program::ID, tuktuk::ID],
        instructions: vec![CompiledInstructionV0 {
            program_id_index: 1,
            accounts: vec![0],
            data: vec![],
        }],
        // A seed may be at most 32 bytes.
        signer_seeds: vec![vec![vec![0u8; 33]]],
    };
    let _ = queue(&mut ctx, 0, TriggerV0::Now, transaction, 0).expect("queue the task");

    let turner = ctx.turner();
    let result = run_task(&mut ctx, 0, &turner, vec![], vec![]);

    assert_eq!(
        refusal(&result),
        code(tuktuk::error::ErrorCode::InvalidSignerSeeds),
        "expected the over-long seed to be refused by name, got {:?}",
        result.as_ref().err().map(|e| &e.err)
    );
}

#[test]
fn a_returned_tasks_account_named_twice_by_the_program_is_read_once() {
    let mut ctx = setup(100, 10_000, 100_000);
    // The instruction names the account its child is returned in twice. Account indices are a
    // list, so a program may name one account as often as it likes.
    let named = queue_returning_task(&mut ctx, 32, 2, vec![0, 1, 2, 1]);

    let turner = ctx.turner();
    let (first, _) = task_pda(&ctx.task_queue, 1);
    let (second, _) = task_pda(&ctx.task_queue, 2);

    let result = run_task_named(&mut ctx, 0, &turner, named, vec![1, 2], vec![first, second]);

    assert!(
        result.is_ok(),
        "run failed: {:?}",
        result.as_ref().err().map(|e| &e.err)
    );
    assert!(
        task_account_exists(&ctx.svm, &first),
        "the returned child should have been created"
    );
    assert!(
        !task_account_exists(&ctx.svm, &second),
        "one child was returned, so only one should exist"
    );
}

#[test]
fn a_returned_task_of_a_few_kilobytes_is_created() {
    // The size a returned task serializes to is measured, not built, so a task of real size
    // costs its own bytes once rather than several times over.
    let mut ctx = setup(100, 10_000, 100_000);
    let named = queue_returning_task(&mut ctx, 4_000, 1, vec![0, 1, 2]);
    let turner = ctx.turner();
    let (child, _) = task_pda(&ctx.task_queue, 1);

    let result = run_task_named(&mut ctx, 0, &turner, named, vec![1], vec![child]);

    assert!(
        result.is_ok(),
        "run failed: {:?}",
        result.as_ref().err().map(|e| &e.err)
    );
    assert!(
        task_account_exists(&ctx.svm, &child),
        "the returned task should have been created"
    );
}

const MIN_CRANK_REWARD: u64 = 10_000;

#[test]
fn a_root_task_that_funds_its_returned_tasks_gets_its_rent_back() {
    let mut ctx = setup(100, MIN_CRANK_REWARD, 100_000);
    let payer = ctx.payer();
    let turner = ctx.turner();
    let start = lamports(&ctx.svm, &payer.pubkey());

    // Padded so that the rent of the root task covers the rent of both returned tasks.
    queue_paid_by(
        &mut ctx,
        &payer,
        0,
        TriggerV0::Now,
        TransactionSourceV0::CompiledV0(returns_padded(vec![child(None), child(None)], 200)),
        2,
    )
    .expect("queue the root task");
    let (root, _) = task_pda(&ctx.task_queue, 0);
    let (first, _) = task_pda(&ctx.task_queue, 1);
    let (second, _) = task_pda(&ctx.task_queue, 2);
    let queue_before = lamports(&ctx.svm, &ctx.task_queue);
    let root_rent = rent_of(&ctx.svm, &root);

    run_task(&mut ctx, 0, &turner, vec![1, 2], vec![first, second]).expect("run the root task");

    let returned_rent = rent_of(&ctx.svm, &first) + rent_of(&ctx.svm, &second);
    assert!(
        root_rent >= returned_rent,
        "the fixture needs a root task whose rent covers the rent of both returned tasks"
    );
    assert_eq!(read_task(&ctx.svm, &first).rent_refund, ctx.task_queue);
    assert_eq!(read_task(&ctx.svm, &second).rent_refund, ctx.task_queue);
    // The task queue paid both returned tasks, and the root task closed to the payer with its
    // whole rent.
    assert_eq!(
        lamports(&ctx.svm, &ctx.task_queue),
        queue_before - returned_rent - 2 * MIN_CRANK_REWARD
    );
    assert_eq!(
        lamports(&ctx.svm, &payer.pubkey()),
        start - MIN_CRANK_REWARD
    );

    run_task(&mut ctx, 1, &turner, vec![], vec![]).expect("run the first returned task");
    run_task(&mut ctx, 2, &turner, vec![], vec![]).expect("run the second returned task");

    // The payer paid the crank reward of the root task, and the task queue paid the crank
    // rewards of the returned tasks and got their rent back. The queue authority paid the fee of
    // the queue transaction, and the crank turner paid the fees of the runs.
    assert_eq!(
        lamports(&ctx.svm, &payer.pubkey()),
        start - MIN_CRANK_REWARD
    );
    assert_eq!(
        lamports(&ctx.svm, &ctx.task_queue),
        queue_before - 2 * MIN_CRANK_REWARD
    );
}

#[test]
fn the_run_of_a_returned_task_names_no_account_of_the_payer() {
    let mut ctx = setup(100, MIN_CRANK_REWARD, 100_000);
    let payer = ctx.payer();
    let turner = ctx.turner();
    queue_paid_by(
        &mut ctx,
        &payer,
        0,
        TriggerV0::Now,
        TransactionSourceV0::CompiledV0(returns_padded(vec![child(None)], 200)),
        1,
    )
    .expect("queue the root task");
    let (returned, _) = task_pda(&ctx.task_queue, 1);
    run_task(&mut ctx, 0, &turner, vec![1], vec![returned]).expect("run the root task");

    let ix = run_task_instruction(
        &ctx,
        1,
        &turner,
        named_accounts(&ctx.svm, &returned),
        vec![],
        vec![],
    );
    let tx = Transaction::new_with_payer(std::slice::from_ref(&ix), Some(&turner.pubkey()));

    // The crank turner builds the run with the rent refund the task holds. That is the task
    // queue, which the run names already, so the transaction is no larger than a run that
    // refunds to the task queue.
    assert!(!tx.message.account_keys.contains(&payer.pubkey()));
    send(&mut ctx.svm, &[ix], &turner, &[&turner]).expect("run the returned task");
}

/// Move `amount` lamports into a queued task from an account that is not its payer.
fn send_lamports_to_task(ctx: &mut Ctx, task_id: u16, amount: u64) {
    let (task, _) = task_pda(&ctx.task_queue, task_id);
    let sender = ctx.turner();
    let ix = solana_sdk::system_instruction::transfer(&sender.pubkey(), &task, amount);
    send(&mut ctx.svm, &[ix], &sender, &[&sender]).expect("send lamports to the task");
}

/// Dequeue a task as the queue authority, with `rent_refund` as the account to pay.
fn dequeue(ctx: &mut Ctx, task_id: u16, rent_refund: Pubkey) -> SendResult {
    let (task, _) = task_pda(&ctx.task_queue, task_id);
    let (task_queue_authority, _) = queue_authority_pda(&ctx.task_queue, &ctx.auth.pubkey());
    let auth = ctx.auth.insecure_clone();
    let ix = Instruction {
        program_id: tuktuk::ID,
        accounts: tuktuk::accounts::DequeuetaskV0 {
            queue_authority: auth.pubkey(),
            rent_refund,
            task_queue_authority,
            task_queue: ctx.task_queue,
            task,
        }
        .to_account_metas(None),
        data: tuktuk::instruction::DequeueTaskV0.data(),
    };
    send(&mut ctx.svm, &[ix], &auth, &[&auth])
}

#[test]
fn a_straddle_refunds_to_the_task_queue() {
    let mut ctx = setup(100, MIN_CRANK_REWARD, 100_000);
    let payer = ctx.payer();
    let turner = ctx.turner();
    let start = lamports(&ctx.svm, &payer.pubkey());

    let named = queue_returning_task_paid_by(&mut ctx, &payer, 4_000, 1, vec![0, 1, 2]);
    let (root, _) = task_pda(&ctx.task_queue, 0);
    let (returned, _) = task_pda(&ctx.task_queue, 1);
    let queue_before = lamports(&ctx.svm, &ctx.task_queue);
    let root_rent = rent_of(&ctx.svm, &root);

    run_task_named(&mut ctx, 0, &turner, named, vec![1], vec![returned])
        .expect("run the root task");

    let returned_rent = rent_of(&ctx.svm, &returned);
    assert!(
        returned_rent > root_rent,
        "the fixture needs a returned task whose rent the root task funds only in part"
    );
    assert_eq!(read_task(&ctx.svm, &returned).rent_refund, ctx.task_queue);
    // The root task pays first with its rent, and the task queue pays the shortfall.
    assert_eq!(
        lamports(&ctx.svm, &ctx.task_queue),
        queue_before - (returned_rent + MIN_CRANK_REWARD - root_rent)
    );
    assert_eq!(
        lamports(&ctx.svm, &payer.pubkey()),
        start - root_rent - MIN_CRANK_REWARD,
        "the root task spent its whole rent, so nothing came back when it closed"
    );
}

#[test]
fn the_budget_counts_the_rent_of_returned_tasks_and_not_their_crank_rewards() {
    // The padding that puts the rent of the root task at or above the rent of both returned
    // tasks, and below that rent plus one crank reward.
    const PADDING: usize = 86;

    let mut ctx = setup(100, MIN_CRANK_REWARD, 100_000);
    let payer = ctx.payer();
    let turner = ctx.turner();
    let start = lamports(&ctx.svm, &payer.pubkey());

    queue_paid_by(
        &mut ctx,
        &payer,
        0,
        TriggerV0::Now,
        TransactionSourceV0::CompiledV0(returns_padded(vec![child(None), child(None)], PADDING)),
        2,
    )
    .expect("queue the root task");
    let (root, _) = task_pda(&ctx.task_queue, 0);
    let (first, _) = task_pda(&ctx.task_queue, 1);
    let (second, _) = task_pda(&ctx.task_queue, 2);
    let queue_before = lamports(&ctx.svm, &ctx.task_queue);
    let root_rent = rent_of(&ctx.svm, &root);

    run_task(&mut ctx, 0, &turner, vec![1, 2], vec![first, second]).expect("run the root task");

    let returned_rent = rent_of(&ctx.svm, &first);
    assert_eq!(rent_of(&ctx.svm, &second), returned_rent);
    assert!(
        2 * returned_rent <= root_rent && root_rent < 2 * returned_rent + MIN_CRANK_REWARD,
        "the fixture needs a root task whose rent covers the rent of both returned tasks and \
         not the crank reward of the first as well"
    );
    // Both returned tasks are in the budget, so the task queue paid both in full.
    assert_eq!(
        lamports(&ctx.svm, &ctx.task_queue),
        queue_before - 2 * (returned_rent + MIN_CRANK_REWARD)
    );
    assert_eq!(
        lamports(&ctx.svm, &payer.pubkey()),
        start - MIN_CRANK_REWARD
    );
}

/// A run of a root task that returned one task.
struct OneReturnedRun {
    root_size: usize,
    returned_size: usize,
    queue_paid: u64,
    returned_cost: u64,
}

/// Queue a root task that returns one task of `payload_len` bytes, send the root task enough
/// lamports to pay the whole of the returned task, and run it.
fn run_root_that_returns_one_task(payload_len: u32) -> OneReturnedRun {
    let mut ctx = setup(100, MIN_CRANK_REWARD, 100_000);
    let payer = ctx.payer();
    let turner = ctx.turner();

    let named = queue_returning_task_paid_by(&mut ctx, &payer, payload_len, 1, vec![0, 1, 2]);
    let (root, _) = task_pda(&ctx.task_queue, 0);
    let (returned, _) = task_pda(&ctx.task_queue, 1);
    let root_size = ctx
        .svm
        .get_account(&root)
        .expect("the root task")
        .data
        .len();
    // More than the rent of any returned task. What the root task does not spend goes to its
    // rent refund when it closes, as it always has.
    send_lamports_to_task(&mut ctx, 0, 500_000_000);
    let queue_before = lamports(&ctx.svm, &ctx.task_queue);

    run_task_named(&mut ctx, 0, &turner, named, vec![1], vec![returned])
        .expect("run the root task");

    assert_eq!(read_task(&ctx.svm, &returned).rent_refund, ctx.task_queue);
    let returned_size = ctx
        .svm
        .get_account(&returned)
        .expect("the returned task")
        .data
        .len();
    OneReturnedRun {
        root_size,
        returned_size,
        queue_paid: queue_before - lamports(&ctx.svm, &ctx.task_queue),
        returned_cost: rent_of(&ctx.svm, &returned) + MIN_CRANK_REWARD,
    }
}

#[test]
fn a_returned_task_one_byte_above_the_budget_is_funded_by_the_root_task() {
    // The payload that makes the returned task the size of the root task, so that its rent is
    // the whole budget.
    const SAME_SIZE: u32 = 196;

    let at_budget = run_root_that_returns_one_task(SAME_SIZE);
    assert_eq!(
        at_budget.returned_size, at_budget.root_size,
        "the fixture needs a returned task of the size of the root task"
    );
    assert_eq!(at_budget.queue_paid, at_budget.returned_cost);

    let above = run_root_that_returns_one_task(SAME_SIZE + 1);
    assert_eq!(
        above.returned_size,
        above.root_size + 1,
        "the fixture needs a returned task one byte larger than the root task"
    );
    assert_eq!(above.queue_paid, 0);
}

/// A returned task whose own transaction carries `padding` bytes, which sets its rent.
fn child_of_size(padding: usize) -> tuktuk::TaskReturnV0 {
    tuktuk::TaskReturnV0 {
        transaction: TransactionSourceV0::CompiledV0(returns_padded(vec![], padding)),
        ..child(None)
    }
}

#[test]
fn a_returned_task_after_one_above_the_budget_is_still_funded_by_the_task_queue() {
    let mut ctx = setup(100, MIN_CRANK_REWARD, 100_000);
    let payer = ctx.payer();
    let turner = ctx.turner();

    // Two small returned tasks, then one that takes the total above the budget, then one that
    // is in the budget the first two left.
    queue_paid_by(
        &mut ctx,
        &payer,
        0,
        TriggerV0::Now,
        TransactionSourceV0::CompiledV0(returns(vec![
            child(None),
            child(None),
            child_of_size(300),
            child(None),
        ])),
        4,
    )
    .expect("queue the root task");
    let (root, _) = task_pda(&ctx.task_queue, 0);
    let returned: Vec<Pubkey> = (1..=4).map(|id| task_pda(&ctx.task_queue, id).0).collect();
    let budget = rent_of(&ctx.svm, &root);
    send_lamports_to_task(&mut ctx, 0, 500_000_000);
    let queue_before = lamports(&ctx.svm, &ctx.task_queue);

    run_task(&mut ctx, 0, &turner, vec![1, 2, 3, 4], returned.clone()).expect("run the root task");

    let rent: Vec<u64> = returned.iter().map(|k| rent_of(&ctx.svm, k)).collect();
    assert!(
        rent[0] + rent[1] + rent[2] > budget,
        "the fixture needs a third returned task that goes above the budget"
    );
    assert!(
        rent[0] + rent[1] + rent[3] <= budget,
        "the fixture needs a fourth returned task in the remaining budget"
    );
    // The task queue paid the first, second and fourth returned tasks. The root task paid the
    // third.
    assert_eq!(
        queue_before - lamports(&ctx.svm, &ctx.task_queue),
        rent[0] + rent[1] + rent[3] + 3 * MIN_CRANK_REWARD
    );
}

#[test]
fn an_over_budget_returned_task_does_not_take_the_rent_kept_for_the_payer() {
    let mut ctx = setup(100, MIN_CRANK_REWARD, 100_000);
    let payer = ctx.payer();
    let turner = ctx.turner();
    let start = lamports(&ctx.svm, &payer.pubkey());

    // Two returned tasks in the budget, then one that goes above it. Nothing tops up the root.
    queue_paid_by(
        &mut ctx,
        &payer,
        0,
        TriggerV0::Now,
        TransactionSourceV0::CompiledV0(returns(vec![
            child(None),
            child(None),
            child_of_size(300),
        ])),
        3,
    )
    .expect("queue the root task");
    let (root, _) = task_pda(&ctx.task_queue, 0);
    let returned: Vec<Pubkey> = (1..=3).map(|id| task_pda(&ctx.task_queue, id).0).collect();
    let root_rent = rent_of(&ctx.svm, &root);
    assert_eq!(read_task(&ctx.svm, &root).rent_amount, root_rent);
    let queue_before = lamports(&ctx.svm, &ctx.task_queue);

    run_task(&mut ctx, 0, &turner, vec![1, 2, 3], returned.clone()).expect("run the root task");

    let rent: Vec<u64> = returned.iter().map(|k| rent_of(&ctx.svm, k)).collect();
    assert!(
        rent[0] + rent[1] <= root_rent,
        "the fixture needs two returned tasks in the budget"
    );
    assert!(
        rent[0] + rent[1] + rent[2] > root_rent,
        "the fixture needs a third returned task that goes above the budget"
    );
    // The root task pays the third returned task only with the rent above what it keeps for
    // the payer. The task queue pays the first two returned tasks and the rest of the third.
    let root_paid = root_rent - rent[0] - rent[1];
    assert_eq!(
        queue_before - lamports(&ctx.svm, &ctx.task_queue),
        rent[0] + rent[1] + 2 * MIN_CRANK_REWARD + rent[2] + MIN_CRANK_REWARD - root_paid
    );

    for id in 1..=3u16 {
        run_task(&mut ctx, id, &turner, vec![], vec![]).expect("run a returned task");
    }

    // The payer gets back the rent the root task kept for it, and pays the crank reward of the
    // root task and what the root task paid toward the third returned task.
    assert_eq!(
        lamports(&ctx.svm, &payer.pubkey()),
        start - MIN_CRANK_REWARD - root_paid
    );
}

#[test]
fn lamports_from_another_account_do_not_raise_what_the_task_queue_pays() {
    let mut ctx = setup(100, MIN_CRANK_REWARD, 100_000);
    let payer = ctx.payer();
    let turner = ctx.turner();

    // A first run, to read the rent of the returned task that the run below returns twice.
    queue(&mut ctx, 10, TriggerV0::Now, returns(vec![child(None)]), 1).expect("queue a task");
    let (measured, _) = task_pda(&ctx.task_queue, 11);
    run_task(&mut ctx, 10, &turner, vec![11], vec![measured]).expect("run it");
    let returned_rent = rent_of(&ctx.svm, &measured);

    let start = lamports(&ctx.svm, &payer.pubkey());
    queue_paid_by(
        &mut ctx,
        &payer,
        0,
        TriggerV0::Now,
        TransactionSourceV0::CompiledV0(returns(vec![child(None), child(None)])),
        2,
    )
    .expect("queue the root task");
    let (root, _) = task_pda(&ctx.task_queue, 0);
    let (first, _) = task_pda(&ctx.task_queue, 1);
    let (second, _) = task_pda(&ctx.task_queue, 2);
    let root_rent = rent_of(&ctx.svm, &root);
    assert!(
        returned_rent <= root_rent && root_rent < 2 * returned_rent,
        "the fixture needs a root task whose rent covers one returned task and not two"
    );

    // Another account sends exactly what the root task lacks to pay both returned tasks.
    let all_returned = 2 * (returned_rent + MIN_CRANK_REWARD);
    send_lamports_to_task(&mut ctx, 0, all_returned - root_rent);
    let queue_before = lamports(&ctx.svm, &ctx.task_queue);

    run_task(&mut ctx, 0, &turner, vec![1, 2], vec![first, second]).expect("run the root task");

    assert_eq!(rent_of(&ctx.svm, &first), returned_rent);
    assert_eq!(rent_of(&ctx.svm, &second), returned_rent);
    // The budget covers one returned task, so the task queue paid one and the root task paid
    // the other with the lamports it was sent.
    assert_eq!(
        lamports(&ctx.svm, &ctx.task_queue),
        queue_before - (returned_rent + MIN_CRANK_REWARD)
    );

    run_task(&mut ctx, 1, &turner, vec![], vec![]).expect("run the first returned task");
    run_task(&mut ctx, 2, &turner, vec![], vec![]).expect("run the second returned task");

    // The root task closed to the payer with what it did not spend: the rent and the crank
    // reward of one returned task. Both returned tasks refunded their rent to the task queue.
    assert_eq!(
        lamports(&ctx.svm, &payer.pubkey()),
        start - root_rent - MIN_CRANK_REWARD + returned_rent + MIN_CRANK_REWARD
    );
    assert_eq!(
        lamports(&ctx.svm, &ctx.task_queue),
        queue_before + returned_rent - MIN_CRANK_REWARD
    );
}

/// The accounts the transaction of a task names, as a crank turner passes them.
fn named_accounts(svm: &LiteSVM, task: &Pubkey) -> Vec<AccountMeta> {
    let TransactionSourceV0::CompiledV0(transaction) = read_task(svm, task).transaction else {
        panic!("the task holds a remote transaction");
    };
    let writable = transaction.num_rw as usize;
    transaction
        .accounts
        .iter()
        .enumerate()
        .map(|(i, key)| {
            if i < writable {
                AccountMeta::new(*key, false)
            } else {
                AccountMeta::new_readonly(*key, false)
            }
        })
        .collect()
}

#[test]
fn a_successor_of_the_same_size_takes_only_its_crank_reward_from_the_task_queue() {
    let mut ctx = setup(100, MIN_CRANK_REWARD, 100_000);
    add_fixture(&mut ctx, cpi_example::ID, "cpi_example.so");
    let payer = ctx.payer();
    let turner = ctx.turner();

    // A task that returns one successor with the same transaction each time it runs.
    queue_paid_by(
        &mut ctx,
        &payer,
        0,
        TriggerV0::Now,
        TransactionSourceV0::CompiledV0(compile_readonly(
            cpi_example::ID,
            &[system_program::ID],
            cpi_example::instruction::RecurringTask.data(),
        )),
        1,
    )
    .expect("queue the root task");

    let mut queue_paid = vec![];
    let mut sizes = vec![];
    for id in 0..3u16 {
        let (running, _) = task_pda(&ctx.task_queue, id);
        let (successor, _) = task_pda(&ctx.task_queue, id + 1);
        let named = named_accounts(&ctx.svm, &running);
        let queue_before = lamports(&ctx.svm, &ctx.task_queue);
        // A successor triggers one second after the run that returned it.
        let now = ctx.svm.clock().unix_timestamp;
        ctx.set_unix_timestamp(now + 2);

        run_task_named(&mut ctx, id, &turner, named, vec![id + 1], vec![successor])
            .expect("run the task");

        assert_eq!(read_task(&ctx.svm, &successor).rent_refund, ctx.task_queue);
        queue_paid.push(queue_before - lamports(&ctx.svm, &ctx.task_queue));
        sizes.push(ctx.svm.get_account(&successor).unwrap().data.len());
    }

    assert!(
        sizes[1] == sizes[0] && sizes[2] == sizes[0],
        "the fixture needs successors of the same size"
    );
    // A successor refunds to the task queue, so it funds its own successor with its rent, and the
    // task queue pays the crank reward of that successor.
    assert_eq!(queue_paid[1..], [MIN_CRANK_REWARD, MIN_CRANK_REWARD]);
}

#[test]
fn a_stale_root_task_closes_to_the_payer_with_its_full_rent() {
    let mut ctx = setup(100, MIN_CRANK_REWARD, 100);
    let payer = ctx.payer();
    let turner = ctx.turner();
    let start = lamports(&ctx.svm, &payer.pubkey());

    let now = ctx.svm.clock().unix_timestamp;
    queue_paid_by(
        &mut ctx,
        &payer,
        0,
        TriggerV0::Timestamp(now),
        TransactionSourceV0::CompiledV0(returns(vec![child(None)])),
        1,
    )
    .expect("queue the root task");
    let (root, _) = task_pda(&ctx.task_queue, 0);
    let (returned, _) = task_pda(&ctx.task_queue, 1);
    let queue_before = lamports(&ctx.svm, &ctx.task_queue);
    ctx.set_unix_timestamp(now + 101);

    run_task(&mut ctx, 0, &turner, vec![1], vec![returned]).expect("close the stale task");

    assert!(!task_account_exists(&ctx.svm, &root));
    assert!(
        !task_account_exists(&ctx.svm, &returned),
        "a stale task does not run, so it returns nothing"
    );
    assert_eq!(
        lamports(&ctx.svm, &payer.pubkey()),
        start - MIN_CRANK_REWARD
    );
    assert_eq!(lamports(&ctx.svm, &ctx.task_queue), queue_before);
}

#[test]
fn a_dequeue_of_a_returned_task_costs_the_payer_nothing() {
    let mut ctx = setup(100, MIN_CRANK_REWARD, 100_000);
    let payer = ctx.payer();
    let turner = ctx.turner();
    let start = lamports(&ctx.svm, &payer.pubkey());
    queue_paid_by(
        &mut ctx,
        &payer,
        0,
        TriggerV0::Now,
        TransactionSourceV0::CompiledV0(returns_padded(vec![child(None)], 200)),
        1,
    )
    .expect("queue the root task");
    let (returned, _) = task_pda(&ctx.task_queue, 1);
    let queue_before = lamports(&ctx.svm, &ctx.task_queue);
    run_task(&mut ctx, 0, &turner, vec![1], vec![returned]).expect("run the root task");
    assert_eq!(read_task(&ctx.svm, &returned).rent_refund, ctx.task_queue);

    let to_the_payer = dequeue(&mut ctx, 1, payer.pubkey());

    assert_eq!(
        refusal(&to_the_payer),
        Some(anchor_lang::error::ErrorCode::ConstraintHasOne as u32)
    );
    assert!(task_account_exists(&ctx.svm, &returned));

    let task_queue = ctx.task_queue;
    dequeue(&mut ctx, 1, task_queue).expect("dequeue the returned task");

    assert!(!task_account_exists(&ctx.svm, &returned));
    // The payer paid the crank reward of the root task and nothing for the returned task. The
    // dequeue gave the task queue back all it paid for the returned task.
    assert_eq!(
        lamports(&ctx.svm, &payer.pubkey()),
        start - MIN_CRANK_REWARD
    );
    assert_eq!(lamports(&ctx.svm, &ctx.task_queue), queue_before);
}

/// Run a task with the largest compute limit a transaction can ask for, as a crank turner does
/// for a task that returns much.
fn run_large_task(
    ctx: &mut Ctx,
    task_id: u16,
    turner: &Keypair,
    named: Vec<AccountMeta>,
    free_task_ids: Vec<u16>,
    free_task_accounts: Vec<Pubkey>,
) -> SendResult {
    let ixs = [
        ComputeBudgetInstruction::set_compute_unit_limit(1_400_000),
        run_task_instruction(
            ctx,
            task_id,
            turner,
            named,
            free_task_ids,
            free_task_accounts,
        ),
    ];
    send(&mut ctx.svm, &ixs, turner, &[turner])
}

/// What the task queue pays for a run in which the root task cannot fund all it returns: the
/// rent and the crank reward of each returned task, less what the root task spent. The root task
/// spent its rent less what it gave back to the payer when it closed.
fn assert_queue_paid_the_shortfall(
    ctx: &Ctx,
    queue_before: u64,
    root_rent: u64,
    payer_refund: u64,
    returned: &[Pubkey],
) {
    let needed: u64 = returned
        .iter()
        .map(|k| rent_of(&ctx.svm, k) + MIN_CRANK_REWARD)
        .sum();
    assert!(
        needed > root_rent,
        "the fixture needs returned tasks the root task cannot fund"
    );
    assert_eq!(
        queue_before - lamports(&ctx.svm, &ctx.task_queue),
        needed - (root_rent - payer_refund)
    );
}

#[test]
fn the_largest_number_of_returned_tasks_takes_only_the_shortfall_from_the_task_queue() {
    let mut ctx = setup(100, MIN_CRANK_REWARD, 100_000);
    add_fixture(&mut ctx, cpi_example::ID, "cpi_example.so");
    let payer = ctx.payer();
    let start = lamports(&ctx.svm, &payer.pubkey());
    let turner = ctx.turner();
    let (queue_authority, _) =
        Pubkey::find_program_address(&[b"queue_authority"], &cpi_example::ID);
    let (task_return_account, _) =
        Pubkey::find_program_address(&[b"task_return_account"], &cpi_example::ID);
    ctx.svm
        .airdrop(&queue_authority, 10_000_000_000)
        .expect("fund the account the return is written from");

    // The cpi-example task that returns fifteen tasks through a tasks account.
    queue_paid_by(
        &mut ctx,
        &payer,
        0,
        TriggerV0::Now,
        TransactionSourceV0::CompiledV0(CompiledTransactionV0 {
            num_rw_signers: 0,
            num_ro_signers: 0,
            num_rw: 2,
            accounts: vec![
                queue_authority,
                task_return_account,
                system_program::ID,
                cpi_example::ID,
            ],
            instructions: vec![CompiledInstructionV0 {
                program_id_index: 3,
                accounts: vec![0, 2, 1],
                data: cpi_example::instruction::RecurringTaskWithAccountReturn.data(),
            }],
            signer_seeds: vec![],
        }),
        15,
    )
    .expect("queue the root task");
    let (root, _) = task_pda(&ctx.task_queue, 0);
    let ids: Vec<u16> = (1..=15).collect();
    let returned: Vec<Pubkey> = ids
        .iter()
        .map(|id| task_pda(&ctx.task_queue, *id).0)
        .collect();
    let named = named_accounts(&ctx.svm, &root);
    let root_rent = rent_of(&ctx.svm, &root);
    let queue_before = lamports(&ctx.svm, &ctx.task_queue);

    run_large_task(&mut ctx, 0, &turner, named, ids, returned.clone()).expect("run the root task");

    // The payer paid the rent and the crank reward of the root task when it queued it.
    let payer_refund = lamports(&ctx.svm, &payer.pubkey()) + root_rent + MIN_CRANK_REWARD - start;
    assert_queue_paid_the_shortfall(&ctx, queue_before, root_rent, payer_refund, &returned);
}

#[test]
fn a_returned_task_of_several_kilobytes_takes_only_the_shortfall_from_the_task_queue() {
    // Near the largest payload the return-example program can write with its heap.
    const PAYLOAD: u32 = 5_250;

    let mut ctx = setup(100, MIN_CRANK_REWARD, 100_000);
    let payer = ctx.payer();
    let start = lamports(&ctx.svm, &payer.pubkey());
    let turner = ctx.turner();
    let named = queue_returning_task_paid_by(&mut ctx, &payer, PAYLOAD, 1, vec![0, 1, 2]);
    let (root, _) = task_pda(&ctx.task_queue, 0);
    let (returned, _) = task_pda(&ctx.task_queue, 1);
    let root_rent = rent_of(&ctx.svm, &root);
    let queue_before = lamports(&ctx.svm, &ctx.task_queue);

    run_large_task(&mut ctx, 0, &turner, named, vec![1], vec![returned])
        .expect("run the root task");

    let payer_refund = lamports(&ctx.svm, &payer.pubkey()) + root_rent + MIN_CRANK_REWARD - start;
    assert_queue_paid_the_shortfall(&ctx, queue_before, root_rent, payer_refund, &[returned]);
}

/// Register `authority` as a queue authority of `task_queue`, as the update authority.
fn add_queue_authority(ctx: &mut Ctx, task_queue: Pubkey, authority: Pubkey) {
    let auth = ctx.auth.insecure_clone();
    let (task_queue_authority, _) = queue_authority_pda(&task_queue, &authority);
    let ix = Instruction {
        program_id: tuktuk::ID,
        accounts: tuktuk::accounts::AddQueueAuthorityV0 {
            payer: auth.pubkey(),
            update_authority: auth.pubkey(),
            queue_authority: authority,
            task_queue_authority,
            task_queue,
            system_program: system_program::ID,
        }
        .to_account_metas(None),
        data: tuktuk::instruction::AddQueueAuthorityV0.data(),
    };
    send(&mut ctx.svm, &[ix], &auth, &[&auth]).expect("add the queue authority");
}

/// A funded account registered as a queue authority of the context's task queue. It is not the
/// fee payer of anything, so its lamports move only when the program moves them.
fn withdrawal_destination(ctx: &mut Ctx) -> Pubkey {
    let destination = Pubkey::new_unique();
    ctx.svm
        .airdrop(&destination, 1_000_000_000)
        .expect("fund the destination");
    add_queue_authority(ctx, ctx.task_queue, destination);
    destination
}

/// Ask `update_authority` to move `amount` lamports from the context's task queue to
/// `queue_authority`, proving the destination with `task_queue_authority`. The task queue must
/// hold at least `min_remaining` lamports afterwards.
fn withdraw_leaving(
    ctx: &mut Ctx,
    update_authority: &Keypair,
    queue_authority: Pubkey,
    task_queue_authority: Pubkey,
    amount: u64,
    min_remaining: u64,
) -> SendResult {
    let ix = Instruction {
        program_id: tuktuk::ID,
        accounts: tuktuk::accounts::WithdrawTaskQueueSurplusV0 {
            update_authority: update_authority.pubkey(),
            queue_authority,
            task_queue_authority,
            task_queue: ctx.task_queue,
        }
        .to_account_metas(None),
        data: tuktuk::instruction::WithdrawTaskQueueSurplusV0 {
            args: tuktuk::WithdrawTaskQueueSurplusArgsV0 {
                amount,
                min_remaining,
            },
        }
        .data(),
    };
    send(&mut ctx.svm, &[ix], update_authority, &[update_authority])
}

/// A withdrawal that states no least balance, so the rent-exempt minimum alone bounds it.
fn withdraw(
    ctx: &mut Ctx,
    update_authority: &Keypair,
    queue_authority: Pubkey,
    task_queue_authority: Pubkey,
    amount: u64,
) -> SendResult {
    withdraw_leaving(
        ctx,
        update_authority,
        queue_authority,
        task_queue_authority,
        amount,
        0,
    )
}

#[test]
fn the_update_authority_withdraws_part_of_the_float_to_a_queue_authority() {
    let mut ctx = setup(100, 10_000, 100_000);
    let auth = ctx.auth.insecure_clone();
    let destination = withdrawal_destination(&mut ctx);
    let (proof, _) = queue_authority_pda(&ctx.task_queue, &destination);
    let queue_before = ctx.svm.get_account(&ctx.task_queue).expect("task queue");
    let destination_before = lamports(&ctx.svm, &destination);

    let result = withdraw(&mut ctx, &auth, destination, proof, 400_000_000);

    assert!(
        result.is_ok(),
        "withdraw failed: {:?}",
        result.as_ref().err().map(|e| &e.err)
    );
    let queue_after = ctx.svm.get_account(&ctx.task_queue).expect("task queue");
    assert_eq!(queue_after.lamports, queue_before.lamports - 400_000_000);
    assert_eq!(
        lamports(&ctx.svm, &destination),
        destination_before + 400_000_000
    );
    assert_eq!(
        queue_after.data, queue_before.data,
        "a withdrawal moves lamports and nothing else"
    );
}

#[test]
fn a_withdrawal_cannot_take_the_task_queue_below_its_rent_exempt_minimum() {
    let mut ctx = setup(100, 10_000, 100_000);
    let auth = ctx.auth.insecure_clone();
    let destination = withdrawal_destination(&mut ctx);
    let (proof, _) = queue_authority_pda(&ctx.task_queue, &destination);
    let queue_before = ctx.svm.get_account(&ctx.task_queue).expect("task queue");
    let destination_before = lamports(&ctx.svm, &destination);
    let minimum = ctx
        .svm
        .minimum_balance_for_rent_exemption(queue_before.data.len());
    let surplus = queue_before.lamports - minimum;

    let too_much = withdraw(&mut ctx, &auth, destination, proof, surplus + 1);

    assert_eq!(
        refusal(&too_much),
        code(tuktuk::error::ErrorCode::TaskQueueInsufficientFunds),
        "one lamport past the surplus should be refused: {:?}",
        too_much.as_ref().err().map(|e| &e.err)
    );
    assert_eq!(lamports(&ctx.svm, &ctx.task_queue), queue_before.lamports);
    assert_eq!(lamports(&ctx.svm, &destination), destination_before);

    // The minimum is the only reserve: the whole surplus can leave.
    let all_of_it = withdraw(&mut ctx, &auth, destination, proof, surplus);

    assert!(
        all_of_it.is_ok(),
        "withdraw failed: {:?}",
        all_of_it.as_ref().err().map(|e| &e.err)
    );
    assert_eq!(lamports(&ctx.svm, &ctx.task_queue), minimum);
    assert_eq!(
        lamports(&ctx.svm, &destination),
        destination_before + surplus
    );
}

#[test]
fn a_withdrawal_cannot_take_the_task_queue_below_the_least_balance_the_caller_states() {
    let mut ctx = setup(100, 10_000, 100_000);
    let auth = ctx.auth.insecure_clone();
    let destination = withdrawal_destination(&mut ctx);
    let (proof, _) = queue_authority_pda(&ctx.task_queue, &destination);
    let queue_before = lamports(&ctx.svm, &ctx.task_queue);
    let destination_before = lamports(&ctx.svm, &destination);
    let amount = 400_000_000;
    let remaining = queue_before - amount;
    assert!(
        remaining > rent_of(&ctx.svm, &ctx.task_queue),
        "the withdrawal should leave the task queue above its rent-exempt minimum"
    );

    let one_short = withdraw_leaving(&mut ctx, &auth, destination, proof, amount, remaining + 1);

    assert_eq!(
        refusal(&one_short),
        code(tuktuk::error::ErrorCode::TaskQueueBelowMinRemaining),
        "one lamport below the stated least balance should be refused: {:?}",
        one_short.as_ref().err().map(|e| &e.err)
    );
    assert_eq!(
        code(tuktuk::error::ErrorCode::TaskQueueBelowMinRemaining),
        Some(6033),
        "the refusal should keep the code that callers already know"
    );
    assert_eq!(lamports(&ctx.svm, &ctx.task_queue), queue_before);
    assert_eq!(lamports(&ctx.svm, &destination), destination_before);

    // The stated least balance is a floor and not a margin: the task queue can end exactly on it.
    let exact = withdraw_leaving(&mut ctx, &auth, destination, proof, amount, remaining);

    assert!(
        exact.is_ok(),
        "withdraw failed: {:?}",
        exact.as_ref().err().map(|e| &e.err)
    );
    assert_eq!(lamports(&ctx.svm, &ctx.task_queue), remaining);
    assert_eq!(
        lamports(&ctx.svm, &destination),
        destination_before + amount
    );
}

#[test]
fn a_withdrawal_below_both_the_minimum_and_the_stated_least_balance_is_refused_for_the_minimum() {
    let mut ctx = setup(100, 10_000, 100_000);
    let auth = ctx.auth.insecure_clone();
    let destination = withdrawal_destination(&mut ctx);
    let (proof, _) = queue_authority_pda(&ctx.task_queue, &destination);
    let queue_before = lamports(&ctx.svm, &ctx.task_queue);
    let destination_before = lamports(&ctx.svm, &destination);
    let minimum = rent_of(&ctx.svm, &ctx.task_queue);
    let surplus = queue_before - minimum;

    let below_both = withdraw_leaving(&mut ctx, &auth, destination, proof, surplus + 1, minimum);

    assert_eq!(
        refusal(&below_both),
        code(tuktuk::error::ErrorCode::TaskQueueInsufficientFunds),
        "a balance below both floors should be refused for the rent-exempt minimum: {:?}",
        below_both.as_ref().err().map(|e| &e.err)
    );
    assert_eq!(lamports(&ctx.svm, &ctx.task_queue), queue_before);
    assert_eq!(lamports(&ctx.svm, &destination), destination_before);
}

#[test]
fn a_task_runs_when_the_task_queue_holds_exactly_its_rent_exempt_minimum() {
    let mut ctx = setup(100, 10_000, 100_000);
    let auth = ctx.auth.insecure_clone();
    let turner = ctx.turner();
    let destination = withdrawal_destination(&mut ctx);
    let (proof, _) = queue_authority_pda(&ctx.task_queue, &destination);
    let minimum = rent_of(&ctx.svm, &ctx.task_queue);
    let surplus = lamports(&ctx.svm, &ctx.task_queue) - minimum;
    withdraw(&mut ctx, &auth, destination, proof, surplus).expect("withdraw the whole surplus");
    // A task that returns nothing, so its run needs nothing from the task queue.
    queue(&mut ctx, 0, TriggerV0::Now, returns(vec![]), 0).expect("queue the task");
    let (task, _) = task_pda(&ctx.task_queue, 0);
    assert_eq!(lamports(&ctx.svm, &ctx.task_queue), minimum);

    let result = run_task(&mut ctx, 0, &turner, vec![], vec![]);

    assert!(
        result.is_ok(),
        "run failed: {:?}",
        result.as_ref().err().map(|e| &e.err)
    );
    assert!(!task_account_exists(&ctx.svm, &task));
    assert_eq!(lamports(&ctx.svm, &ctx.task_queue), minimum);
}

/// Queue, as task 0, a root task that returns `children` tasks. Returns the free task ids and
/// accounts a turner passes to run it.
fn queue_root_that_returns(ctx: &mut Ctx, children: u8) -> (Vec<u16>, Vec<Pubkey>) {
    let returned = (0..children).map(|_| child(None)).collect();
    queue(ctx, 0, TriggerV0::Now, returns(returned), children).expect("queue the root task");
    let ids: Vec<u16> = (1..=u16::from(children)).collect();
    let accounts = ids
        .iter()
        .map(|id| task_pda(&ctx.task_queue, *id).0)
        .collect();
    (ids, accounts)
}

/// The lamports one run of a root task that returns `children` tasks takes from the task queue,
/// measured from a run against a task queue that keeps its full balance.
fn lamports_a_run_takes_from_the_task_queue(children: u8) -> u64 {
    let mut ctx = setup(100, 10_000, 100_000);
    let turner = ctx.turner();
    let (ids, accounts) = queue_root_that_returns(&mut ctx, children);
    let queue_before = lamports(&ctx.svm, &ctx.task_queue);
    run_task(&mut ctx, 0, &turner, ids, accounts).expect("run the root task");
    queue_before - lamports(&ctx.svm, &ctx.task_queue)
}

/// Withdraw from the context's task queue until it holds exactly `balance` lamports.
fn withdraw_down_to(ctx: &mut Ctx, balance: u64) {
    let auth = ctx.auth.insecure_clone();
    let destination = withdrawal_destination(ctx);
    let (proof, _) = queue_authority_pda(&ctx.task_queue, &destination);
    let amount = lamports(&ctx.svm, &ctx.task_queue) - balance;
    withdraw(ctx, &auth, destination, proof, amount).expect("withdraw down to the balance");
}

#[test]
fn a_task_runs_when_the_task_queue_holds_its_minimum_and_exactly_what_the_run_needs() {
    // The task queue pays for what the root task returns.
    let needed = lamports_a_run_takes_from_the_task_queue(2);
    assert!(needed > 0, "the run should need the task queue's lamports");
    let mut ctx = setup(100, 10_000, 100_000);
    let turner = ctx.turner();
    let (ids, accounts) = queue_root_that_returns(&mut ctx, 2);
    let minimum = rent_of(&ctx.svm, &ctx.task_queue);
    withdraw_down_to(&mut ctx, minimum + needed);
    assert_eq!(lamports(&ctx.svm, &ctx.task_queue), minimum + needed);

    let result = run_task(&mut ctx, 0, &turner, ids, accounts);

    assert!(
        result.is_ok(),
        "run failed: {:?}",
        result.as_ref().err().map(|e| &e.err)
    );
    assert_eq!(lamports(&ctx.svm, &ctx.task_queue), minimum);
}

#[test]
fn a_run_that_would_leave_the_task_queue_one_lamport_below_its_minimum_is_refused() {
    let needed = lamports_a_run_takes_from_the_task_queue(2);
    assert!(needed > 0, "the run should need the task queue's lamports");
    let mut ctx = setup(100, 10_000, 100_000);
    let turner = ctx.turner();
    let (ids, accounts) = queue_root_that_returns(&mut ctx, 2);
    let (task, _) = task_pda(&ctx.task_queue, 0);
    let minimum = rent_of(&ctx.svm, &ctx.task_queue);
    withdraw_down_to(&mut ctx, minimum + needed - 1);
    assert_eq!(lamports(&ctx.svm, &ctx.task_queue), minimum + needed - 1);
    let task_before = ctx.svm.get_account(&task).expect("the root task");

    let result = run_task(&mut ctx, 0, &turner, ids, accounts);

    assert_eq!(
        refusal(&result),
        code(tuktuk::error::ErrorCode::TaskQueueInsufficientFunds),
        "one lamport short of the run's needs should be refused: {:?}",
        result.as_ref().err().map(|e| &e.err)
    );
    assert_eq!(lamports(&ctx.svm, &ctx.task_queue), minimum + needed - 1);
    assert_eq!(
        ctx.svm.get_account(&task).expect("the root task"),
        task_before
    );
}

#[test]
fn a_root_task_pays_its_returned_task_when_the_task_queue_holds_its_minimum() {
    let mut ctx = setup(100, MIN_CRANK_REWARD, 100_000);
    let payer = ctx.payer();
    let turner = ctx.turner();
    // The rent of the root task covers its returned task, so the task queue would pay that task
    // if it could.
    queue_paid_by(
        &mut ctx,
        &payer,
        0,
        TriggerV0::Now,
        TransactionSourceV0::CompiledV0(returns_padded(vec![child(None)], 200)),
        1,
    )
    .expect("queue the root task");
    let (root, _) = task_pda(&ctx.task_queue, 0);
    let (returned, _) = task_pda(&ctx.task_queue, 1);
    let minimum = rent_of(&ctx.svm, &ctx.task_queue);
    withdraw_down_to(&mut ctx, minimum);
    let root_lamports = lamports(&ctx.svm, &root);
    let payer_before = lamports(&ctx.svm, &payer.pubkey());

    let result = run_task(&mut ctx, 0, &turner, vec![1], vec![returned]);

    assert!(
        result.is_ok(),
        "run failed: {:?}",
        result.as_ref().err().map(|e| &e.err)
    );
    assert!(task_account_exists(&ctx.svm, &returned));
    assert_eq!(read_task(&ctx.svm, &returned).rent_refund, ctx.task_queue);
    // The task queue paid nothing. The root task paid the rent and crank reward of its returned
    // task and its own crank reward, and closed to the payer with the rest.
    assert_eq!(lamports(&ctx.svm, &ctx.task_queue), minimum);
    let returned_rent = rent_of(&ctx.svm, &returned);
    assert_eq!(
        lamports(&ctx.svm, &returned),
        returned_rent + MIN_CRANK_REWARD
    );
    assert_eq!(
        lamports(&ctx.svm, &payer.pubkey()),
        payer_before + root_lamports - MIN_CRANK_REWARD - returned_rent - MIN_CRANK_REWARD
    );
}

#[test]
fn a_returned_task_pays_for_its_own_returned_task_when_the_task_queue_holds_its_minimum() {
    let mut ctx = setup(100, MIN_CRANK_REWARD, 100_000);
    let payer = ctx.payer();
    let turner = ctx.turner();
    // Padded so that the rent of the returned task covers the rent and crank reward of the task
    // it returns in turn.
    let returning = tuktuk::TaskReturnV0 {
        transaction: TransactionSourceV0::CompiledV0(returns_padded(vec![child(None)], 200)),
        free_tasks: 1,
        ..child(None)
    };
    queue_paid_by(
        &mut ctx,
        &payer,
        0,
        TriggerV0::Now,
        TransactionSourceV0::CompiledV0(returns(vec![returning])),
        1,
    )
    .expect("queue the root task");
    let (returned, _) = task_pda(&ctx.task_queue, 1);
    let (grandchild, _) = task_pda(&ctx.task_queue, 2);
    run_task(&mut ctx, 0, &turner, vec![1], vec![returned]).expect("run the root task");
    assert_eq!(read_task(&ctx.svm, &returned).rent_refund, ctx.task_queue);
    let budget = read_task(&ctx.svm, &returned).rent_amount;
    let returned_lamports = lamports(&ctx.svm, &returned);
    let minimum = rent_of(&ctx.svm, &ctx.task_queue);
    withdraw_down_to(&mut ctx, minimum);

    run_task(&mut ctx, 1, &turner, vec![2], vec![grandchild]).expect("run the returned task");

    let grandchild_rent = rent_of(&ctx.svm, &grandchild);
    assert!(
        grandchild_rent + MIN_CRANK_REWARD <= budget,
        "the fixture needs a returned task whose rent covers the task it returns"
    );
    assert_eq!(read_task(&ctx.svm, &grandchild).rent_refund, ctx.task_queue);
    assert_eq!(
        lamports(&ctx.svm, &grandchild),
        grandchild_rent + MIN_CRANK_REWARD
    );
    // The returned task paid the whole of the task it returned, paid its crank reward, and
    // closed to the task queue with the rest. The task queue paid nothing.
    assert_eq!(
        lamports(&ctx.svm, &ctx.task_queue),
        minimum + returned_lamports - MIN_CRANK_REWARD - grandchild_rent - MIN_CRANK_REWARD
    );
}

/// Queue, as task 0, a root task that `payer` pays for and that returns `children` tasks. The
/// root task is padded by `padding` bytes so that its rent covers the rent of the tasks it
/// returns. Returns the root task, the free task ids, and the accounts a turner passes to run it.
fn queue_paid_root_that_returns(
    ctx: &mut Ctx,
    payer: &Keypair,
    children: u8,
    padding: usize,
) -> (Pubkey, Vec<u16>, Vec<Pubkey>) {
    let returned = (0..children).map(|_| child(None)).collect();
    queue_paid_by(
        ctx,
        payer,
        0,
        TriggerV0::Now,
        TransactionSourceV0::CompiledV0(returns_padded(returned, padding)),
        children,
    )
    .expect("queue the root task");
    let ids: Vec<u16> = (1..=u16::from(children)).collect();
    let accounts = ids
        .iter()
        .map(|id| task_pda(&ctx.task_queue, *id).0)
        .collect();
    (task_pda(&ctx.task_queue, 0).0, ids, accounts)
}

/// The rent and crank reward of one task that a root task returns, measured from a run in which
/// the task queue keeps its full balance and so pays the whole of it.
fn cost_of_a_returned_task() -> u64 {
    let mut ctx = setup(100, MIN_CRANK_REWARD, 100_000);
    let payer = ctx.payer();
    let turner = ctx.turner();
    let (_, ids, accounts) = queue_paid_root_that_returns(&mut ctx, &payer, 1, 200);
    let queue_before = lamports(&ctx.svm, &ctx.task_queue);
    run_task(&mut ctx, 0, &turner, ids, accounts.clone()).expect("run the root task");
    let cost = queue_before - lamports(&ctx.svm, &ctx.task_queue);
    assert_eq!(cost, rent_of(&ctx.svm, &accounts[0]) + MIN_CRANK_REWARD);
    cost
}

#[test]
fn the_task_queue_funds_a_returned_task_when_its_surplus_equals_the_task_cost() {
    let cost = cost_of_a_returned_task();
    let mut ctx = setup(100, MIN_CRANK_REWARD, 100_000);
    let payer = ctx.payer();
    let turner = ctx.turner();
    let (root, ids, accounts) = queue_paid_root_that_returns(&mut ctx, &payer, 1, 200);
    let minimum = rent_of(&ctx.svm, &ctx.task_queue);
    withdraw_down_to(&mut ctx, minimum + cost);
    let root_lamports = lamports(&ctx.svm, &root);
    let payer_before = lamports(&ctx.svm, &payer.pubkey());

    let result = run_task(&mut ctx, 0, &turner, ids, accounts.clone());

    assert!(
        result.is_ok(),
        "run failed: {:?}",
        result.as_ref().err().map(|e| &e.err)
    );
    // The task queue paid the whole of the returned task. The root task paid its own crank
    // reward and closed to the payer with the rest.
    assert_eq!(lamports(&ctx.svm, &ctx.task_queue), minimum);
    assert_eq!(lamports(&ctx.svm, &accounts[0]), cost);
    assert_eq!(
        lamports(&ctx.svm, &payer.pubkey()),
        payer_before + root_lamports - MIN_CRANK_REWARD
    );
}

#[test]
fn the_root_task_pays_its_returned_task_when_the_task_queue_surplus_is_one_lamport_below_the_task_cost(
) {
    let cost = cost_of_a_returned_task();
    let mut ctx = setup(100, MIN_CRANK_REWARD, 100_000);
    let payer = ctx.payer();
    let turner = ctx.turner();
    let (root, ids, accounts) = queue_paid_root_that_returns(&mut ctx, &payer, 1, 200);
    let minimum = rent_of(&ctx.svm, &ctx.task_queue);
    withdraw_down_to(&mut ctx, minimum + cost - 1);
    let root_lamports = lamports(&ctx.svm, &root);
    let payer_before = lamports(&ctx.svm, &payer.pubkey());

    let result = run_task(&mut ctx, 0, &turner, ids, accounts.clone());

    assert!(
        result.is_ok(),
        "run failed: {:?}",
        result.as_ref().err().map(|e| &e.err)
    );
    // The task queue paid nothing. The root task paid the whole of its returned task and its own
    // crank reward, and closed to the payer with the rest.
    assert_eq!(lamports(&ctx.svm, &ctx.task_queue), minimum + cost - 1);
    assert_eq!(lamports(&ctx.svm, &accounts[0]), cost);
    assert_eq!(
        lamports(&ctx.svm, &payer.pubkey()),
        payer_before + root_lamports - MIN_CRANK_REWARD - cost
    );
}

#[test]
fn two_returned_tasks_share_the_task_queue_surplus() {
    let cost = cost_of_a_returned_task();
    let mut ctx = setup(100, MIN_CRANK_REWARD, 100_000);
    let payer = ctx.payer();
    let turner = ctx.turner();
    let (root, ids, accounts) = queue_paid_root_that_returns(&mut ctx, &payer, 2, 400);
    let minimum = rent_of(&ctx.svm, &ctx.task_queue);
    withdraw_down_to(&mut ctx, minimum + 2 * cost - 1);
    let budget = read_task(&ctx.svm, &root).rent_amount;
    let root_lamports = lamports(&ctx.svm, &root);
    let payer_before = lamports(&ctx.svm, &payer.pubkey());

    let result = run_task(&mut ctx, 0, &turner, ids, accounts.clone());

    assert!(
        result.is_ok(),
        "run failed: {:?}",
        result.as_ref().err().map(|e| &e.err)
    );
    assert!(
        2 * (cost - MIN_CRANK_REWARD) <= budget,
        "the fixture needs a root task whose rent covers the rent of both tasks it returns"
    );
    // The surplus covers one returned task and not two. The task queue paid the first, and the
    // root task paid the second and its own crank reward, and closed to the payer with the rest.
    assert_eq!(lamports(&ctx.svm, &ctx.task_queue), minimum + cost - 1);
    assert_eq!(lamports(&ctx.svm, &accounts[0]), cost);
    assert_eq!(lamports(&ctx.svm, &accounts[1]), cost);
    assert_eq!(
        lamports(&ctx.svm, &payer.pubkey()),
        payer_before + root_lamports - MIN_CRANK_REWARD - cost
    );
}

/// Queue, as task 0, a root task that returns one task, which in turn returns two tasks. The
/// returned task refunds to the task queue. Returns the returned task and the free task ids and
/// accounts a turner passes to run it.
fn queue_returned_task_that_returns_two(ctx: &mut Ctx) -> (Pubkey, Vec<u16>, Vec<Pubkey>) {
    let turner = ctx.turner();
    let returning = tuktuk::TaskReturnV0 {
        transaction: TransactionSourceV0::CompiledV0(returns(vec![child(None), child(None)])),
        free_tasks: 2,
        ..child(None)
    };
    queue(ctx, 0, TriggerV0::Now, returns(vec![returning]), 1).expect("queue the root task");
    let (returned, _) = task_pda(&ctx.task_queue, 1);
    run_task(ctx, 0, &turner, vec![1], vec![returned]).expect("run the root task");
    let ids = vec![2, 3];
    let accounts = ids
        .iter()
        .map(|id| task_pda(&ctx.task_queue, *id).0)
        .collect();
    (returned, ids, accounts)
}

#[test]
fn a_task_that_refunds_to_the_task_queue_pays_its_over_budget_returned_task_after_an_in_budget_one()
{
    // Measure the two tasks the returned task returns from a run against a task queue that keeps
    // its full balance.
    let (first_cost, second_cost) = {
        let mut ctx = setup(100, MIN_CRANK_REWARD, 100_000);
        let turner = ctx.turner();
        let (_, ids, accounts) = queue_returned_task_that_returns_two(&mut ctx);
        run_task(&mut ctx, 1, &turner, ids, accounts.clone()).expect("run the returned task");
        (
            lamports(&ctx.svm, &accounts[0]),
            lamports(&ctx.svm, &accounts[1]),
        )
    };
    let first_rent = first_cost - MIN_CRANK_REWARD;
    let second_rent = second_cost - MIN_CRANK_REWARD;
    let mut ctx = setup(100, MIN_CRANK_REWARD, 100_000);
    let turner = ctx.turner();
    let (returned, ids, accounts) = queue_returned_task_that_returns_two(&mut ctx);
    assert_eq!(read_task(&ctx.svm, &returned).rent_refund, ctx.task_queue);
    let budget = read_task(&ctx.svm, &returned).rent_amount;
    assert_eq!(
        lamports(&ctx.svm, &returned),
        budget + MIN_CRANK_REWARD,
        "a returned task holds its rent and crank reward"
    );
    assert!(
        first_rent <= budget && first_rent + second_rent > budget,
        "the fixture needs a first task inside the rent budget and a second over it"
    );
    // The returned task pays its whole rent toward the two tasks, so the task queue needs the
    // rest. Had the task queue fronted the first task, the returned task would keep that rent
    // and the task queue would need it as well. The surplus is one lamport short of that.
    let needed = first_cost + second_cost - budget;
    let minimum = rent_of(&ctx.svm, &ctx.task_queue);
    withdraw_down_to(&mut ctx, minimum + needed + first_rent - 1);

    let result = run_task(&mut ctx, 1, &turner, ids, accounts.clone());

    assert!(
        result.is_ok(),
        "run failed: {:?}",
        result.as_ref().err().map(|e| &e.err)
    );
    assert!(!task_account_exists(&ctx.svm, &returned));
    assert_eq!(lamports(&ctx.svm, &accounts[0]), first_cost);
    assert_eq!(lamports(&ctx.svm, &accounts[1]), second_cost);
    // The task queue paid what the returned task could not, and the returned task closed to the
    // task queue with nothing left after its crank reward.
    assert_eq!(
        lamports(&ctx.svm, &ctx.task_queue),
        minimum + first_rent - 1
    );
}

#[test]
fn a_run_that_needs_more_than_the_task_queue_holds_is_refused() {
    let needed = lamports_a_run_takes_from_the_task_queue(4);
    let mut ctx = setup(100, 10_000, 100_000);
    let turner = ctx.turner();
    let (ids, accounts) = queue_root_that_returns(&mut ctx, 4);
    let minimum = rent_of(&ctx.svm, &ctx.task_queue);
    withdraw_down_to(&mut ctx, minimum);
    assert_eq!(lamports(&ctx.svm, &ctx.task_queue), minimum);
    assert!(
        needed > lamports(&ctx.svm, &ctx.task_queue),
        "the run should need more than the whole balance: {needed} of {minimum}"
    );

    let result = run_task(&mut ctx, 0, &turner, ids, accounts);

    assert_eq!(
        refusal(&result),
        code(tuktuk::error::ErrorCode::TaskQueueInsufficientFunds),
        "{:?}",
        result.as_ref().err().map(|e| &e.err)
    );
    assert_eq!(lamports(&ctx.svm, &ctx.task_queue), minimum);
}

#[test]
fn a_withdrawal_of_more_than_the_task_queue_holds_is_refused() {
    let mut ctx = setup(100, 10_000, 100_000);
    let auth = ctx.auth.insecure_clone();
    let destination = withdrawal_destination(&mut ctx);
    let (proof, _) = queue_authority_pda(&ctx.task_queue, &destination);
    let queue_before = lamports(&ctx.svm, &ctx.task_queue);
    let destination_before = lamports(&ctx.svm, &destination);

    for amount in [queue_before + 1, u64::MAX] {
        let result = withdraw(&mut ctx, &auth, destination, proof, amount);

        assert_eq!(
            refusal(&result),
            code(tuktuk::error::ErrorCode::TaskQueueInsufficientFunds),
            "a withdrawal of {amount} should be refused by name: {:?}",
            result.as_ref().err().map(|e| &e.err)
        );
        assert_eq!(lamports(&ctx.svm, &ctx.task_queue), queue_before);
        assert_eq!(lamports(&ctx.svm, &destination), destination_before);
    }
}

#[test]
fn a_signer_that_is_not_the_update_authority_cannot_withdraw() {
    let mut ctx = setup(100, 10_000, 100_000);
    let destination = withdrawal_destination(&mut ctx);
    let (proof, _) = queue_authority_pda(&ctx.task_queue, &destination);
    let stranger = ctx.turner();
    let queue_before = lamports(&ctx.svm, &ctx.task_queue);
    let destination_before = lamports(&ctx.svm, &destination);

    let result = withdraw(&mut ctx, &stranger, destination, proof, 400_000_000);

    assert_eq!(
        refusal(&result),
        Some(u32::from(anchor_lang::error::ErrorCode::ConstraintHasOne)),
        "{:?}",
        result.as_ref().err().map(|e| &e.err)
    );
    assert_eq!(lamports(&ctx.svm, &ctx.task_queue), queue_before);
    assert_eq!(lamports(&ctx.svm, &destination), destination_before);
}

#[test]
fn a_withdrawal_the_update_authority_did_not_sign_is_refused() {
    let mut ctx = setup(100, 10_000, 100_000);
    let update_authority = ctx.auth.pubkey();
    let destination = withdrawal_destination(&mut ctx);
    let (proof, _) = queue_authority_pda(&ctx.task_queue, &destination);
    let stranger = ctx.turner();
    let queue_before = lamports(&ctx.svm, &ctx.task_queue);
    let destination_before = lamports(&ctx.svm, &destination);

    // The accounts are stated here and not built from the program's own account list, so this
    // test and not the program says that the update authority is not a signer.
    let ix = Instruction {
        program_id: tuktuk::ID,
        accounts: vec![
            AccountMeta::new_readonly(update_authority, false),
            AccountMeta::new(destination, false),
            AccountMeta::new_readonly(proof, false),
            AccountMeta::new(ctx.task_queue, false),
        ],
        data: tuktuk::instruction::WithdrawTaskQueueSurplusV0 {
            args: tuktuk::WithdrawTaskQueueSurplusArgsV0 {
                amount: 400_000_000,
                min_remaining: 0,
            },
        }
        .data(),
    };
    let result = send(&mut ctx.svm, &[ix], &stranger, &[&stranger]);

    assert_eq!(
        refusal(&result),
        Some(u32::from(anchor_lang::error::ErrorCode::AccountNotSigner)),
        "{:?}",
        result.as_ref().err().map(|e| &e.err)
    );
    assert_eq!(lamports(&ctx.svm, &ctx.task_queue), queue_before);
    assert_eq!(lamports(&ctx.svm, &destination), destination_before);
}

#[test]
fn a_withdrawal_to_an_account_that_is_not_a_queue_authority_is_refused() {
    let mut ctx = setup(100, 10_000, 100_000);
    let auth = ctx.auth.insecure_clone();
    let destination = Pubkey::new_unique();
    ctx.svm
        .airdrop(&destination, 1_000_000_000)
        .expect("fund the destination");
    let (proof, _) = queue_authority_pda(&ctx.task_queue, &destination);
    let queue_before = lamports(&ctx.svm, &ctx.task_queue);

    let result = withdraw(&mut ctx, &auth, destination, proof, 400_000_000);

    assert_eq!(
        refusal(&result),
        Some(u32::from(
            anchor_lang::error::ErrorCode::AccountNotInitialized
        )),
        "{:?}",
        result.as_ref().err().map(|e| &e.err)
    );
    assert_eq!(lamports(&ctx.svm, &ctx.task_queue), queue_before);
    assert_eq!(lamports(&ctx.svm, &destination), 1_000_000_000);
}

#[test]
fn a_withdrawal_to_a_queue_authority_of_a_different_task_queue_is_refused() {
    let mut ctx = setup(100, 10_000, 100_000);
    let auth = ctx.auth.insecure_clone();
    let (config, _) = config_pda();
    let (other_queue, _) = task_queue_pda(&config, 1);
    let (other_name_mapping, _) = name_mapping_pda(&config, "other");
    let init = Instruction {
        program_id: tuktuk::ID,
        accounts: tuktuk::accounts::InitializeTaskQueueV0 {
            payer: auth.pubkey(),
            tuktuk_config: config,
            update_authority: auth.pubkey(),
            task_queue: other_queue,
            task_queue_name_mapping: other_name_mapping,
            system_program: system_program::ID,
        }
        .to_account_metas(None),
        data: tuktuk::instruction::InitializeTaskQueueV0 {
            args: tuktuk::InitializeTaskQueueArgsV0 {
                min_crank_reward: 10_000,
                name: "other".to_string(),
                capacity: 100,
                lookup_tables: vec![],
                stale_task_age: 100_000,
            },
        }
        .data(),
    };
    send(&mut ctx.svm, &[init], &auth, &[&auth]).expect("initialize the other task queue");
    let destination = Pubkey::new_unique();
    ctx.svm
        .airdrop(&destination, 1_000_000_000)
        .expect("fund the destination");
    add_queue_authority(&mut ctx, other_queue, destination);
    let (proof, _) = queue_authority_pda(&other_queue, &destination);
    let queue_before = lamports(&ctx.svm, &ctx.task_queue);

    let result = withdraw(&mut ctx, &auth, destination, proof, 400_000_000);

    assert_eq!(
        refusal(&result),
        Some(u32::from(anchor_lang::error::ErrorCode::ConstraintSeeds)),
        "{:?}",
        result.as_ref().err().map(|e| &e.err)
    );
    assert_eq!(lamports(&ctx.svm, &ctx.task_queue), queue_before);
    assert_eq!(lamports(&ctx.svm, &destination), 1_000_000_000);
}

fn read_config(svm: &LiteSVM) -> TuktukConfigV0 {
    let account = svm
        .get_account(&config_pda().0)
        .expect("the config account");
    TuktukConfigV0::try_deserialize(&mut account.data.as_slice()).expect("deserialize the config")
}

/// Close the context's task queue, which is the newest one, then create a task queue as a new
/// owner. The new queue goes where a client puts it: at the address of the config's
/// `next_task_queue_id`. The context then holds the new queue and its owner. Returns the address
/// of the closed queue.
fn replace_task_queue_as_a_new_owner(ctx: &mut Ctx) -> Pubkey {
    let closed = ctx.task_queue;
    let auth = ctx.auth.insecure_clone();
    let (config, _) = config_pda();
    let (task_queue_authority, _) = queue_authority_pda(&closed, &auth.pubkey());
    let remove_authority = Instruction {
        program_id: tuktuk::ID,
        accounts: tuktuk::accounts::RemoveQueueAuthorityV0 {
            payer: auth.pubkey(),
            rent_refund: auth.pubkey(),
            update_authority: auth.pubkey(),
            queue_authority: auth.pubkey(),
            task_queue_authority,
            task_queue: closed,
        }
        .to_account_metas(None),
        data: tuktuk::instruction::RemoveQueueAuthorityV0.data(),
    };
    // "q" is the name `setup` gave the queue.
    let (closed_name_mapping, _) = name_mapping_pda(&config, "q");
    let close = Instruction {
        program_id: tuktuk::ID,
        accounts: tuktuk::accounts::CloseTaskQueueV0 {
            rent_refund: auth.pubkey(),
            payer: auth.pubkey(),
            update_authority: auth.pubkey(),
            tuktuk_config: config,
            task_queue: closed,
            task_queue_name_mapping: closed_name_mapping,
            system_program: system_program::ID,
        }
        .to_account_metas(None),
        data: tuktuk::instruction::CloseTaskQueueV0.data(),
    };
    send(&mut ctx.svm, &[remove_authority, close], &auth, &[&auth]).expect("close the task queue");

    let owner = Keypair::new();
    ctx.svm
        .airdrop(&owner.pubkey(), 1_000_000_000_000)
        .expect("fund the new owner");
    let name = "q2";
    let (task_queue, _) = task_queue_pda(&config, read_config(&ctx.svm).next_task_queue_id);
    let (task_queue_name_mapping, _) = name_mapping_pda(&config, name);
    let init = Instruction {
        program_id: tuktuk::ID,
        accounts: tuktuk::accounts::InitializeTaskQueueV0 {
            payer: owner.pubkey(),
            tuktuk_config: config,
            update_authority: owner.pubkey(),
            task_queue,
            task_queue_name_mapping,
            system_program: system_program::ID,
        }
        .to_account_metas(None),
        data: tuktuk::instruction::InitializeTaskQueueV0 {
            args: tuktuk::InitializeTaskQueueArgsV0 {
                min_crank_reward: 10_000,
                name: name.to_string(),
                capacity: 100,
                lookup_tables: vec![],
                stale_task_age: 100_000,
            },
        }
        .data(),
    };
    send(&mut ctx.svm, &[init], &owner, &[&owner]).expect("initialize the new task queue");

    ctx.auth = owner;
    ctx.task_queue = task_queue;
    add_queue_authority(ctx, task_queue, ctx.auth.pubkey());
    closed
}

#[test]
fn a_task_queue_created_after_the_newest_one_closed_gets_a_new_address() {
    let mut ctx = setup(100, 10_000, 100_000);

    let closed = replace_task_queue_as_a_new_owner(&mut ctx);

    assert_ne!(
        ctx.task_queue, closed,
        "the new task queue should not get the address of the closed one"
    );
    // `setup` created task queue 0 and no other, so the new one is task queue 1.
    let (config, _) = config_pda();
    assert_eq!(ctx.task_queue, task_queue_pda(&config, 1).0);
    assert_eq!(
        read_config(&ctx.svm).next_task_queue_id,
        2,
        "the close of a task queue should not give its id back"
    );
}

#[test]
fn a_task_queue_is_not_created_when_no_ids_are_left() {
    let mut ctx = setup(100, 10_000, 100_000);
    let (config, _) = config_pda();
    let mut exhausted = read_config(&ctx.svm);
    exhausted.next_task_queue_id = u32::MAX;
    let mut data = Vec::new();
    exhausted
        .try_serialize(&mut data)
        .expect("serialize the config");
    let mut account = ctx.svm.get_account(&config).expect("the config account");
    account.data = data;
    ctx.svm
        .set_account(config, account)
        .expect("write the config");

    let auth = ctx.auth.insecure_clone();
    let name = "last";
    let init = Instruction {
        program_id: tuktuk::ID,
        accounts: tuktuk::accounts::InitializeTaskQueueV0 {
            payer: auth.pubkey(),
            tuktuk_config: config,
            update_authority: auth.pubkey(),
            task_queue: task_queue_pda(&config, u32::MAX).0,
            task_queue_name_mapping: name_mapping_pda(&config, name).0,
            system_program: system_program::ID,
        }
        .to_account_metas(None),
        data: tuktuk::instruction::InitializeTaskQueueV0 {
            args: tuktuk::InitializeTaskQueueArgsV0 {
                min_crank_reward: 10_000,
                name: name.to_string(),
                capacity: 100,
                lookup_tables: vec![],
                stale_task_age: 100_000,
            },
        }
        .data(),
    };
    let result = send(&mut ctx.svm, &[init], &auth, &[&auth]);

    assert_eq!(
        refusal(&result),
        code(tuktuk::error::ErrorCode::TaskQueueIdsExhausted),
        "the last id should not be issued, since the next id would not fit: {:?}",
        result.as_ref().err().map(|e| &e.err)
    );
    assert_eq!(read_config(&ctx.svm).next_task_queue_id, u32::MAX);
}

fn read_task_queue(svm: &LiteSVM, task_queue: &Pubkey) -> tuktuk::state::TaskQueueV0 {
    let account = svm.get_account(task_queue).expect("the task queue account");
    tuktuk::state::TaskQueueV0::try_deserialize(&mut account.data.as_slice())
        .expect("deserialize the task queue")
}

/// Sets the exists bit of `id` with no task account, which is the state that program versions
/// before 0.2.8 left behind.
fn orphan_task_id(ctx: &mut Ctx, id: u16) {
    let mut task_queue = read_task_queue(&ctx.svm, &ctx.task_queue);
    task_queue
        .set_task_exists(id, true)
        .expect("set the exists bit");
    let mut data = Vec::new();
    task_queue
        .try_serialize(&mut data)
        .expect("serialize the task queue");
    let mut account = ctx
        .svm
        .get_account(&ctx.task_queue)
        .expect("the task queue account");
    account.data[..data.len()].copy_from_slice(&data);
    ctx.svm
        .set_account(ctx.task_queue, account)
        .expect("write the task queue");
}

fn clear_orphaned_task_ids(
    ctx: &mut Ctx,
    signer: &Keypair,
    ids: Vec<u16>,
    tasks: Vec<Pubkey>,
) -> SendResult {
    let mut accounts = tuktuk::accounts::ClearOrphanedTaskIdsV0 {
        update_authority: signer.pubkey(),
        task_queue: ctx.task_queue,
    }
    .to_account_metas(None);
    accounts.extend(
        tasks
            .into_iter()
            .map(|t| AccountMeta::new_readonly(t, false)),
    );
    let ix = Instruction {
        program_id: tuktuk::ID,
        accounts,
        data: tuktuk::instruction::ClearOrphanedTaskIdsV0 {
            args: tuktuk::ClearOrphanedTaskIdsArgsV0 { ids },
        }
        .data(),
    };
    send(&mut ctx.svm, &[ix], signer, &[signer])
}

fn task_id_exists(ctx: &Ctx, id: u16) -> bool {
    read_task_queue(&ctx.svm, &ctx.task_queue)
        .task_exists(id)
        .expect("id in range")
}

#[test]
fn the_update_authority_frees_task_ids_that_have_no_task_account() {
    let mut ctx = setup(100, 10_000, 100_000);
    orphan_task_id(&mut ctx, 3);
    orphan_task_id(&mut ctx, 70);
    let auth = ctx.auth.insecure_clone();
    let tasks = vec![
        task_pda(&ctx.task_queue, 3).0,
        task_pda(&ctx.task_queue, 70).0,
    ];

    clear_orphaned_task_ids(&mut ctx, &auth, vec![3, 70], tasks).expect("clear the ids");

    assert!(!task_id_exists(&ctx, 3));
    assert!(!task_id_exists(&ctx, 70));
}

#[test]
fn a_task_id_with_a_task_account_is_not_freed() {
    let mut ctx = setup(100, 10_000, 100_000);
    queue(&mut ctx, 0, TriggerV0::Now, returns(vec![]), 0).expect("queue the task");
    let auth = ctx.auth.insecure_clone();
    let task = task_pda(&ctx.task_queue, 0).0;

    let result = clear_orphaned_task_ids(&mut ctx, &auth, vec![0], vec![task]);

    assert_eq!(
        refusal(&result),
        code(tuktuk::error::ErrorCode::TaskAccountExists)
    );
    assert!(task_id_exists(&ctx, 0));
}

#[test]
fn a_task_id_whose_task_address_the_program_owns_is_not_freed() {
    let mut ctx = setup(100, 10_000, 100_000);
    orphan_task_id(&mut ctx, 3);
    let auth = ctx.auth.insecure_clone();
    let task = task_pda(&ctx.task_queue, 3).0;
    ctx.svm
        .set_account(
            task,
            Account {
                lamports: 1_000_000,
                data: vec![],
                owner: tuktuk::ID,
                executable: false,
                rent_epoch: 0,
            },
        )
        .expect("write the task address");

    let result = clear_orphaned_task_ids(&mut ctx, &auth, vec![3], vec![task]);

    assert_eq!(
        refusal(&result),
        code(tuktuk::error::ErrorCode::TaskAccountExists),
        "only an id whose task address the system program owns has no task account: {:?}",
        result.as_ref().err().map(|e| &e.err)
    );
    assert!(task_id_exists(&ctx, 3));
}

#[test]
fn a_task_id_that_is_not_in_use_is_refused() {
    let mut ctx = setup(100, 10_000, 100_000);
    let auth = ctx.auth.insecure_clone();
    let task = task_pda(&ctx.task_queue, 5).0;

    let result = clear_orphaned_task_ids(&mut ctx, &auth, vec![5], vec![task]);

    assert_eq!(
        refusal(&result),
        code(tuktuk::error::ErrorCode::TaskNotQueued)
    );
}

#[test]
fn a_task_account_that_is_not_the_pda_of_the_id_is_refused() {
    let mut ctx = setup(100, 10_000, 100_000);
    orphan_task_id(&mut ctx, 3);
    let auth = ctx.auth.insecure_clone();
    let other = task_pda(&ctx.task_queue, 4).0;

    let result = clear_orphaned_task_ids(&mut ctx, &auth, vec![3], vec![other]);

    assert_eq!(
        refusal(&result),
        code(tuktuk::error::ErrorCode::InvalidTaskPDA)
    );
    assert!(task_id_exists(&ctx, 3));
}

#[test]
fn ids_without_one_task_account_each_are_refused() {
    let mut ctx = setup(100, 10_000, 100_000);
    orphan_task_id(&mut ctx, 3);
    orphan_task_id(&mut ctx, 4);
    let auth = ctx.auth.insecure_clone();
    let task = task_pda(&ctx.task_queue, 3).0;

    let result = clear_orphaned_task_ids(&mut ctx, &auth, vec![3, 4], vec![task]);

    assert_eq!(
        refusal(&result),
        code(tuktuk::error::ErrorCode::OrphanedTaskIdCountMismatch)
    );
    assert!(task_id_exists(&ctx, 3));
}

#[test]
fn only_the_update_authority_frees_task_ids() {
    let mut ctx = setup(100, 10_000, 100_000);
    orphan_task_id(&mut ctx, 3);
    let stranger = ctx.payer();
    let task = task_pda(&ctx.task_queue, 3).0;

    let result = clear_orphaned_task_ids(&mut ctx, &stranger, vec![3], vec![task]);

    assert_eq!(
        refusal(&result),
        Some(u32::from(anchor_lang::error::ErrorCode::ConstraintHasOne))
    );
    assert!(task_id_exists(&ctx, 3));
}

/// A run clears the exists bit of its task before the task's instructions run. Task 0 dequeues
/// itself, and the dequeue must find the task no longer queued.
#[test]
fn a_task_is_not_queued_while_its_instructions_run() {
    let mut ctx = setup(100, 10_000, 100_000);
    let (task, _) = task_pda(&ctx.task_queue, 0);
    let seed = b"test".to_vec();
    let (signer, signer_bump) =
        Pubkey::find_program_address(&[b"custom", ctx.task_queue.as_ref(), &seed], &tuktuk::ID);
    let task_queue = ctx.task_queue;
    add_queue_authority(&mut ctx, task_queue, signer);
    let (task_queue_authority, _) = queue_authority_pda(&ctx.task_queue, &signer);

    let named = vec![
        AccountMeta::new(signer, false),
        AccountMeta::new(ctx.auth.pubkey(), false),
        AccountMeta::new(ctx.task_queue, false),
        AccountMeta::new(task, false),
        AccountMeta::new_readonly(task_queue_authority, false),
        AccountMeta::new_readonly(tuktuk::ID, false),
    ];
    let transaction = CompiledTransactionV0 {
        num_rw_signers: 1,
        num_ro_signers: 0,
        num_rw: 3,
        accounts: named.iter().map(|m| m.pubkey).collect(),
        // dequeue_task_v0: queue_authority, rent_refund, task_queue_authority, task_queue, task.
        instructions: vec![CompiledInstructionV0 {
            program_id_index: 5,
            accounts: vec![0, 1, 4, 2, 3],
            data: tuktuk::instruction::DequeueTaskV0.data(),
        }],
        signer_seeds: vec![vec![seed, vec![signer_bump]]],
    };
    queue(&mut ctx, 0, TriggerV0::Now, transaction, 0).expect("queue the task");

    let turner = ctx.turner();
    let result = run_task_named(&mut ctx, 0, &turner, named, vec![], vec![]);

    assert_eq!(
        refusal(&result),
        code(tuktuk::error::ErrorCode::TaskNotQueued),
        "the task's own dequeue should find its exists bit clear: {:?}",
        result.as_ref().err().map(|e| (&e.err, &e.meta.logs))
    );
    assert!(task_account_exists(&ctx.svm, &task));
}

#[test]
fn custom_signer_seeds_sign_only_for_the_task_queue_that_derived_them() {
    let mut ctx = setup(100, 10_000, 100_000);
    let seed = b"seed".to_vec();
    let (signer, signer_bump) =
        Pubkey::find_program_address(&[b"custom", ctx.task_queue.as_ref(), &seed], &tuktuk::ID);
    ctx.svm
        .airdrop(&signer, 1_000_000_000)
        .expect("fund the signer");

    replace_task_queue_as_a_new_owner(&mut ctx);
    // The seeds must also make an address under the new queue, so that the refusal below is
    // about the signature and not about the seeds.
    Pubkey::create_program_address(
        &[b"custom", ctx.task_queue.as_ref(), &seed, &[signer_bump]],
        &tuktuk::ID,
    )
    .expect("the seeds should make an address under the new task queue");

    let destination = Pubkey::new_unique();
    let transaction = CompiledTransactionV0 {
        num_rw_signers: 1,
        num_ro_signers: 0,
        num_rw: 1,
        accounts: vec![signer, destination, system_program::ID],
        instructions: vec![CompiledInstructionV0 {
            program_id_index: 2,
            accounts: vec![0, 1],
            data: solana_sdk::system_instruction::transfer(&signer, &destination, 500_000_000).data,
        }],
        signer_seeds: vec![vec![seed, vec![signer_bump]]],
    };
    let _ = queue(&mut ctx, 0, TriggerV0::Now, transaction, 0).expect("queue the task");
    let turner = ctx.turner();
    let named = vec![
        AccountMeta::new(signer, false),
        AccountMeta::new(destination, false),
        AccountMeta::new_readonly(system_program::ID, false),
    ];
    let result = run_task_named(&mut ctx, 0, &turner, named, vec![], vec![]);

    assert!(
        matches!(
            result.as_ref().err().map(|e| &e.err),
            Some(TransactionError::InstructionError(
                _,
                InstructionError::MissingRequiredSignature
            ))
        ),
        "a task of another task queue should not sign as the signer: {:?}",
        result.as_ref().err().map(|e| &e.err)
    );
    assert_eq!(lamports(&ctx.svm, &signer), 1_000_000_000);
    assert_eq!(lamports(&ctx.svm, &destination), 0);
}

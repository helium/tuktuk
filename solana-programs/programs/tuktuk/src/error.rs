use anchor_lang::prelude::*;

#[error_code]
pub enum ErrorCode {
    #[msg("Task already exists")]
    TaskAlreadyExists,
    #[msg("Signer account mismatched account in definition")]
    InvalidSigner,
    #[msg("Writable account mismatched account in definition")]
    InvalidWritable,
    #[msg("Account mismatched account in definition")]
    InvalidAccount,
    #[msg("Invalid data increase")]
    InvalidDataIncrease,
    #[msg("Task not ready")]
    TaskNotReady,
    #[msg("Task queue not empty")]
    TaskQueueNotEmpty,
    #[msg("Free task account not empty")]
    FreeTaskAccountNotEmpty,
    #[msg("Invalid task PDA")]
    InvalidTaskPDA,
    #[msg("Task queue insufficient funds")]
    TaskQueueInsufficientFunds,
    #[msg("Sig verification failed")]
    SigVerificationFailed,
    #[msg("Invalid transaction source")]
    InvalidTransactionSource,
    #[msg("Invalid task verification hash")]
    InvalidVerificationAccountsHash,
    #[msg("Invalid rent refund")]
    InvalidRentRefund,
    #[msg("Invalid task id")]
    InvalidTaskId,
    #[msg("Don't use the dummy instruction")]
    DummyInstruction,
    #[msg("Invalid description length")]
    InvalidDescriptionLength,
    #[msg("Task queue has queue authorities")]
    TaskQueueHasQueueAuthorities,
    #[msg("Free tasks must be less than the capacity of the task queue")]
    FreeTasksGreaterThanCapacity,
    #[msg("Task ID is already in use")]
    TaskIdAlreadyInUse,
    #[msg("Duplicate task IDs provided")]
    DuplicateTaskIds,
    #[msg("Number of free task IDs does not match number of free task accounts")]
    MismatchedFreeTaskCounts,
    #[msg("Too many returned tasks, increase free tasks count")]
    TooManyReturnedTasks,
    #[msg("Malformed remote transaction")]
    MalformedRemoteTransaction,
    #[msg("Invalid account key")]
    InvalidAccountKey,
    #[msg("Invalid crank reward")]
    InvalidCrankReward,
    // Codes are positional and clients match on them, so variants are only ever appended.
    #[msg("Signer seeds do not resolve to a valid PDA")]
    InvalidSignerSeeds,
    #[msg("Instruction references an account index that was not provided")]
    InvalidAccountIndex,
    #[msg("Returned tasks account is not owned by the program that returned it")]
    InvalidTasksAccountOwner,
    #[msg("Returned task crank reward exceeds the task queue's min crank reward")]
    CrankRewardExceedsMax,
    #[msg("Returned task is too large")]
    ReturnedTaskTooLarge,
    #[msg("stale_task_age may only be increased")]
    StaleTaskAgeCannotDecrease,
    #[msg("Task is not queued (already dequeued, or currently running)")]
    TaskNotQueued,
    #[msg("Task queue would hold less than the minimum the caller asked to leave")]
    TaskQueueBelowMinRemaining,
    #[msg("run_task_v0 must be called at the top level of the transaction")]
    MustBeTopLevel,
    #[msg("Task id is not below the task queue's capacity")]
    TaskIdOutOfRange,
    #[msg("No task queue ids are left to issue")]
    TaskQueueIdsExhausted,
    #[msg("The task account of this id exists, so the id is in use")]
    TaskAccountExists,
    #[msg("The number of task accounts does not match the number of task ids")]
    OrphanedTaskIdCountMismatch,
}

use anchor_lang::prelude::*;

use crate::{error::ErrorCode, state::TaskQueueV0};

#[derive(AnchorSerialize, AnchorDeserialize, Clone, Default)]
pub struct ClearOrphanedTaskIdsArgsV0 {
    /// The task ids to free. The remaining accounts are the task PDAs of these ids, in the same
    /// order.
    pub ids: Vec<u16>,
}

/// Clears the exists bit of task ids that have no task account. Program versions before 0.2.8
/// could set the bit of a returned task and then fail to create its account, so these ids stay
/// marked as used and no instruction can free them.
#[derive(Accounts)]
pub struct ClearOrphanedTaskIdsV0<'info> {
    pub update_authority: Signer<'info>,
    #[account(
      mut,
      has_one = update_authority,
    )]
    pub task_queue: Box<Account<'info, TaskQueueV0>>,
}

pub fn handler<'info>(
    ctx: Context<'_, '_, '_, 'info, ClearOrphanedTaskIdsV0<'info>>,
    args: ClearOrphanedTaskIdsArgsV0,
) -> Result<()> {
    require_eq!(
        args.ids.len(),
        ctx.remaining_accounts.len(),
        ErrorCode::OrphanedTaskIdCountMismatch
    );
    let task_queue_key = ctx.accounts.task_queue.key();
    for (id, task) in args.ids.iter().zip(ctx.remaining_accounts) {
        require!(
            ctx.accounts.task_queue.task_exists(*id)?,
            ErrorCode::TaskNotQueued
        );
        let (key, _) = Pubkey::find_program_address(
            &[b"task", task_queue_key.as_ref(), &id.to_le_bytes()],
            ctx.program_id,
        );
        require_keys_eq!(key, task.key(), ErrorCode::InvalidTaskPDA);
        // An address with no account reads as empty and owned by the system program. Any other
        // owner means the address holds an account, even when its data is empty.
        require!(
            task.data_is_empty() && *task.owner == System::id(),
            ErrorCode::TaskAccountExists
        );
        ctx.accounts.task_queue.set_task_exists(*id, false)?;
    }
    Ok(())
}

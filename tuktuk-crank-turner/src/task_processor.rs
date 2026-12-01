use std::{cmp::max, sync::Arc};

use futures::{Stream, StreamExt, TryStreamExt};
use solana_sdk::{instruction::InstructionError, signer::Signer, transaction::TransactionError};
use solana_transaction_utils::{error::Error as TransactionQueueError, queue::TransactionTask};
use tokio_graceful_shutdown::SubsystemHandle;
use tracing::{debug, info};
use tuktuk_program::{TaskQueueV0, TaskV0};
use tuktuk_sdk::{
    client::GetAnchorAccount,
    compiled_transaction::{next_available_task_ids_excluding_in_progress, run_ix_with_free_tasks},
};

use crate::{
    metrics::{TASKS_COMPLETED, TASKS_FAILED, TASKS_IN_PROGRESS, TASK_IDS_RESERVED},
    task_context::TaskContext,
    task_queue::TimedTask,
};

impl TimedTask {
    pub async fn get_task_queue(
        &self,
        ctx: Arc<TaskContext>,
    ) -> Result<TaskQueueV0, tuktuk_sdk::error::Error> {
        ctx.task_queues_client
            .get_task_queue(self.task_queue_key)
            .await
            .ok()
            .flatten()
            .ok_or(tuktuk_sdk::error::Error::AccountNotFound)
    }

    pub async fn get_available_task_ids(
        &self,
        ctx: Arc<TaskContext>,
    ) -> Result<Vec<u16>, anyhow::Error> {
        let task_queue = self.get_task_queue(ctx.clone()).await?;
        let task_ids = ctx
            .task_state_client
            .get_in_progress_tasks(self.task_queue_key)
            .await
            .map_err(|_| anyhow::anyhow!("task state channel closed"))?;

        TASKS_IN_PROGRESS
            .with_label_values(&[self.task_queue_name.as_str()])
            .inc();
        TASK_IDS_RESERVED
            .with_label_values(&[self.task_queue_name.as_str()])
            .set(task_ids.len() as i64);

        let next_available = next_available_task_ids_excluding_in_progress(
            task_queue.capacity,
            &task_queue.task_bitmap,
            self.task.free_tasks,
            &task_ids,
            rand::random_range(0..task_queue.task_bitmap.len()),
        )?;
        ctx.task_state_client
            .add_in_progress_tasks(
                self.task_queue_key,
                next_available.iter().cloned().collect(),
            )
            .await;
        Ok(next_available)
    }

    async fn handle_ix_err(
        &self,
        ctx: Arc<TaskContext>,
        err: tuktuk_sdk::error::Error,
    ) -> anyhow::Result<()> {
        info!(?self.task_key, ?self.task_time, ?err, "getting instructions failed");
        let ctx = ctx.clone();
        match err {
            tuktuk_sdk::error::Error::AccountNotFound => {
                info!("lookup table accounts, removing from queue");
                self.handle_completion(ctx, None, 0).await
            }
            // A remote server refuses a task that is closed or replaced, and a retry gets the
            // same answer. The chain, not the server's reply, decides that the task is gone.
            _ if self.is_closed_or_replaced(&ctx).await => {
                info!(?self.task_key, "task closed or replaced, removing from queue");
                self.release_task_ids(&ctx).await?;
                TASKS_FAILED
                    .with_label_values(&[self.task_queue_name.as_str(), "ClosedOrReplaced"])
                    .inc();
                Ok(())
            }
            _ => {
                self.handle_completion(
                    ctx,
                    Some(TransactionQueueError::RawSimulatedTransactionError(
                        format!("Failed to get instructions: {err:?}"),
                    )),
                    0,
                )
                .await
            }
        }
    }

    /// A failed read proves nothing, so it counts as not gone and the task is retried.
    async fn is_closed_or_replaced(&self, ctx: &TaskContext) -> bool {
        match ctx
            .rpc_client
            .anchor_account::<TaskV0>(&self.task_key)
            .await
        {
            Ok(None) => true,
            Ok(Some(task)) => task.queued_at != self.task.queued_at,
            Err(_) => false,
        }
    }

    async fn release_task_ids(&self, ctx: &TaskContext) -> anyhow::Result<()> {
        ctx.task_state_client
            .remove_in_progress_tasks(
                self.task_queue_key,
                self.in_flight_task_ids.iter().cloned().collect(),
            )
            .await;
        let task_ids = ctx
            .task_state_client
            .get_in_progress_tasks(self.task_queue_key)
            .await
            .map_err(|_| anyhow::anyhow!("task state channel closed"))?;
        TASK_IDS_RESERVED
            .with_label_values(&[self.task_queue_name.as_str()])
            .set(task_ids.len() as i64);

        TASKS_IN_PROGRESS
            .with_label_values(&[self.task_queue_name.as_str()])
            .dec();
        Ok(())
    }

    pub async fn process(&mut self, ctx: Arc<TaskContext>) -> anyhow::Result<()> {
        let TaskContext {
            payer,
            tx_sender,
            task_queue,
            profitability,
            ..
        } = &*ctx;

        // Maybe delay the task by 5-10 seconds if it's not profitable
        if self.total_retries == 0 && !self.profitability_delayed {
            let now = *ctx.now_rx.borrow();
            let should_delay = profitability.should_delay(&self.task_queue_name).await;
            if should_delay {
                let delay = rand::random_range(5..15);
                debug!(?self.task_key, ?delay, "task is from unprofitable queue, delaying");
                task_queue
                    .add_task(TimedTask {
                        profitability_delayed: true,
                        task_time: max(now, self.task_time) + delay,
                        ..self.clone()
                    })
                    .await?;
                return Ok(());
            }
        }

        let task_queue = self.get_task_queue(ctx.clone()).await?;

        let maybe_next_available = self.get_available_task_ids(ctx.clone()).await;
        let next_available = match maybe_next_available {
            Ok(next_available) => next_available,
            Err(err) => {
                info!(
                    ?err,
                    ?self.task_queue_name,
                    ?self.task_key,
                    "failed to get available task ids, requeuing task"
                );
                let now = *ctx.now_rx.borrow();
                let base_delay = 30 * (1 << self.total_retries);
                let jitter = rand::random_range(0..60); // Jitter up to 1 minute to prevent conflicts with other turners
                let retry_delay = base_delay + jitter;
                ctx.task_queue
                    .add_task(TimedTask {
                        task: self.task.clone(),
                        total_retries: self.total_retries + 1,
                        in_flight_task_ids: vec![],
                        profitability_delayed: self.profitability_delayed,
                        // Try again in 10-30 seconds
                        task_time: now + retry_delay,
                        ..self.clone()
                    })
                    .await?;
                TASKS_IN_PROGRESS
                    .with_label_values(&[self.task_queue_name.as_str()])
                    .dec();
                return Ok(());
            }
        };
        self.in_flight_task_ids = next_available.clone();

        let maybe_run_ix = if let Some(cached_result) = self.cached_result.clone() {
            Ok(cached_result)
        } else {
            run_ix_with_free_tasks(
                self.task_key,
                &self.task,
                payer.pubkey(),
                next_available,
                task_queue.lookup_tables.clone(),
                ctx.rpc_client.as_ref(),
            )
            .await
        };

        let run_ix = match maybe_run_ix {
            Ok(run_ix) => run_ix,
            Err(err) => return self.handle_ix_err(ctx.clone(), err).await,
        };

        tx_sender
            .send(TransactionTask {
                worth: self.task.crank_reward,
                task: TimedTask {
                    in_flight_task_ids: run_ix.free_task_ids,
                    ..self.clone()
                },
                instructions: run_ix.instructions,
                lookup_tables: Some(run_ix.lookup_tables),
            })
            .await?;

        Ok(())
    }

    pub async fn handle_completion(
        &self,
        ctx: Arc<TaskContext>,
        err: Option<TransactionQueueError>,
        tx_fee: u64,
    ) -> anyhow::Result<()> {
        self.release_task_ids(&ctx).await?;

        // Record the result
        ctx.profitability
            .record_transaction_result(
                &self.task_queue_name,
                if err.is_none() {
                    self.task.crank_reward
                } else {
                    0
                },
                tx_fee,
            )
            .await;

        if let Some(err) = err {
            let label = match err {
                TransactionQueueError::SimulatedTransactionError(_) => "Simulated",
                TransactionQueueError::TransactionError(_) => "Transaction",
                TransactionQueueError::RawTransactionError(_) => "RawTransaction",
                TransactionQueueError::FeeTooHigh => "FeeTooHigh",
                TransactionQueueError::IxGroupTooLarge => "IxGroupTooLarge",
                TransactionQueueError::RawSimulatedTransactionError(_) => "RawSimulated",
                // Distinct from RawSimulated: the simulation was never read, so this counts a
                // task the turner declined to send rather than one the chain refused.
                TransactionQueueError::UndecodableSimulation(_) => "UndecodableSimulation",
                TransactionQueueError::RpcError(_) => "RpcError",
                TransactionQueueError::InstructionError(_) => "InstructionError",
                TransactionQueueError::SerializationError(_) => "SerializationError",
                TransactionQueueError::CompileError(_) => "CompileError",
                TransactionQueueError::SignerError(_) => "SignerError",
                TransactionQueueError::StaleTransaction => "StaleTransaction",
                TransactionQueueError::ChannelClosed => "ChannelClosed",
                TransactionQueueError::MaxRetriesExceeded => "MaxRetriesExceeded",
                // `Error` is non_exhaustive, so a variant added upstream counts here rather than
                // failing this build. A label of its own is worth adding when one earns it.
                _ => "Other",
            };
            TASKS_FAILED
                .with_label_values(&[self.task_queue_name.as_str(), label])
                .inc();
            match err {
                TransactionQueueError::FeeTooHigh => {
                    info!(?self.task_key, ?err, "task fee too high");
                    let now = *ctx.now_rx.borrow();
                    ctx.task_queue
                        .add_task(TimedTask {
                            task: self.task.clone(),
                            total_retries: self.total_retries,
                            in_flight_task_ids: vec![],
                            profitability_delayed: self.profitability_delayed,
                            // Try again in 10-30 seconds
                            task_time: now + rand::random_range(10..30),
                            ..self.clone()
                        })
                        .await?;
                }
                // Handle task not found (simulated)
                TransactionQueueError::SimulatedTransactionError(
                    TransactionError::InstructionError(_, InstructionError::Custom(code)),
                ) if code == 3012 && ctx.rpc_client.get_account(&self.task_key).await.is_err() => {
                    info!(?self.task_key, "task not found, removing from queue");
                }
                // Handle task not found (real)
                TransactionQueueError::TransactionError(TransactionError::InstructionError(
                    _,
                    InstructionError::Custom(code),
                )) if code == 3012 && ctx.rpc_client.get_account(&self.task_key).await.is_err() => {
                    info!(?self.task_key, "task not found, removing from queue");
                }
                // Handle task not ready
                // There's a race condition where the task was already completed and replaced with a new one,
                // yet we're still trying to process the old task.
                TransactionQueueError::TransactionError(TransactionError::InstructionError(
                    _,
                    InstructionError::Custom(code),
                )) if code == 6005
                    && ctx
                        .rpc_client
                        .anchor_account::<TaskV0>(&self.task_key)
                        .await
                        .ok()
                        .flatten()
                        .is_some_and(|acc| acc.queued_at != self.task.queued_at) =>
                {
                    info!(?self.task_key, "task was already replaced, skipping");
                }
                TransactionQueueError::SimulatedTransactionError(
                    TransactionError::InstructionError(_, InstructionError::Custom(code)),
                ) if code == 6005
                    && ctx
                        .rpc_client
                        .anchor_account::<TaskV0>(&self.task_key)
                        .await
                        .ok()
                        .flatten()
                        .is_some_and(|acc| acc.queued_at != self.task.queued_at) =>
                {
                    info!(?self.task_key, "task was already replaced, skipping");
                }
                TransactionQueueError::RawTransactionError(_)
                | TransactionQueueError::SimulatedTransactionError(_)
                | TransactionQueueError::TransactionError(_)
                | TransactionQueueError::RpcError(_)
                | TransactionQueueError::ChannelClosed
                | TransactionQueueError::MaxRetriesExceeded
                | TransactionQueueError::RawSimulatedTransactionError(_)
                // Retries with RawSimulatedTransactionError: the simulation was unreadable,
                // not refused, so the next attempt may read it. `Error` is non_exhaustive, so
                // the compiler will not flag a variant missing from this list -- it falls to
                // the `_` arm below and is never retried.
                | TransactionQueueError::UndecodableSimulation(_) => {
                    if self.total_retries < self.max_retries && !self.is_cleanup_task {
                        let base_delay = 30 * (1 << self.total_retries);
                        let jitter = rand::random_range(0..60); // Jitter up to 1 minute to prevent conflicts with other turners
                        let retry_delay = base_delay + jitter;
                        info!(
                            ?self.task_key,
                            ?self.task_time,
                            ?err,
                            ?retry_delay,
                            "task transaction failed, retrying"
                        );
                        let now = *ctx.now_rx.borrow();

                        ctx.task_queue
                            .add_task(TimedTask {
                                task: self.task.clone(),
                                total_retries: self.total_retries + 1,
                                // Try again when task is stale
                                task_time: now + retry_delay,
                                ..self.clone()
                            })
                            .await?;
                    } else if !self.is_cleanup_task {
                        info!(
                            "task {:?} failed after {} retries",
                            self.task_key, self.max_retries
                        );
                        let task_queue = self.get_task_queue(ctx.clone()).await?;
                        ctx.task_queue
                            .add_task(TimedTask {
                                task: self.task.clone(),
                                total_retries: 0,
                                task_time: self.task_time + task_queue.stale_task_age as u64,
                                in_flight_task_ids: vec![],
                                is_cleanup_task: true,
                                cached_result: None,
                                ..self.clone()
                            })
                            .await?;
                        TASKS_FAILED
                            .with_label_values(&[self.task_queue_name.as_str(), "RetriesExceeded"])
                            .inc();
                    }
                }
                TransactionQueueError::StaleTransaction => {
                    info!(?self.task_key, ?err, "task stale, trying again");
                    let now = *ctx.now_rx.borrow();
                    ctx.task_queue
                        .add_task(TimedTask {
                            task: self.task.clone(),
                            total_retries: self.total_retries,
                            in_flight_task_ids: vec![],
                            profitability_delayed: self.profitability_delayed,
                            // Try again immediately
                            task_time: now,
                            ..self.clone()
                        })
                        .await?;
                }
                _ => {
                    info!(?self.task_key, ?err, "task failed");
                }
            }
        } else {
            TASKS_COMPLETED
                .with_label_values(&[self.task_queue_name.as_str()])
                .inc();
        }
        Ok(())
    }
}

pub async fn process_tasks<T: Stream<Item = TimedTask> + Sized>(
    tasks: Box<T>,
    ctx: Arc<TaskContext>,
    handle: SubsystemHandle,
) -> anyhow::Result<()> {
    let fut = tasks
        .map(anyhow::Ok)
        .try_for_each_concurrent(Some(5), |task| {
            let ctx = ctx.clone();
            async move { task.clone().process(ctx).await }
        });
    tokio::select! {
        _ = handle.on_shutdown_requested() => {
            info!("shutdown requested, stopping tasks queue");
            Ok(())
        }
        res = fut => {
            info!("tasks queue finished");
            res
        }
    }
}

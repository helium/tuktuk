import * as anchor from "@coral-xyz/anchor";
import { BN, Program } from "@coral-xyz/anchor";
import { Tuktuk } from "../target/types/tuktuk";
import { CpiExample } from "../target/types/cpi_example";
import {
  init,
  taskQueueKey,
  taskQueueNameMappingKey,
  tuktukConfigKey,
  compileTransaction,
  CompiledTransactionV0,
  taskKey,
  runTask,
  customSignerKey,
  RemoteTaskTransactionV0,
  taskQueueAuthorityKey,
  nextAvailableTaskIds,
} from "@helium/tuktuk-sdk";
import {
  AccountMeta,
  Keypair,
  PublicKey,
  SystemProgram,
  SYSVAR_INSTRUCTIONS_PUBKEY,
  TransactionInstruction,
} from "@solana/web3.js";
import chai from "chai";
import {
  createAtaAndMint,
  createMint,
  populateMissingDraftInfo,
  sendAndConfirmWithRetry,
  sendInstructions,
  toVersionedTx,
  withPriorityFees,
} from "@helium/spl-utils";
import { ensureIdls, makeid, readyTasks } from "./utils";
import {
  createAssociatedTokenAccountInstruction,
  createTransferInstruction,
  getAssociatedTokenAddressSync,
} from "@solana/spl-token";
import { sign } from "tweetnacl";
const { expect } = chai;

describe("nextAvailableTaskIds", () => {
  // 100 ids need 13 bytes, so the final byte carries bits 100..103. They are zero and so read
  // as unused, while the program refuses any id at or past capacity.
  const capacity = 100;
  const bitmap = Buffer.alloc(Math.ceil(capacity / 8));

  it("never returns an id at or past capacity", () => {
    // Fill every byte but the last, leaving only the trailing partial byte to pick from.
    bitmap.fill(0xff, 0, bitmap.length - 1);
    bitmap[bitmap.length - 1] = 0;

    expect(nextAvailableTaskIds(bitmap, 4, false, capacity)).to.deep.eq([
      96, 97, 98, 99,
    ]);
    // That byte carries bits 96..103 and all eight read as free. Capacity is what makes four
    // of them ids the queue has, so asking for eight is asking for more than it holds.
    expect(() => nextAvailableTaskIds(bitmap, 8, false, capacity)).to.throw(
      /4 free ids/,
    );
  });

  it("offers exactly capacity ids when the whole queue is free", () => {
    // Taking every id and then asking for one more is the bound itself, rather than a sample
    // that happens to avoid the tail.
    bitmap.fill(0);
    const ids = nextAvailableTaskIds(bitmap, capacity, false, capacity);
    expect(ids).to.have.length(capacity);
    expect(Math.max(...ids)).to.eq(capacity - 1);
    expect(() =>
      nextAvailableTaskIds(bitmap, capacity + 1, false, capacity),
    ).to.throw(/free ids/);
  });
});

describe("tuktuk", () => {
  // Configure the client to use the local cluster.
  anchor.setProvider(anchor.AnchorProvider.local("http://127.0.0.1:8899"));

  let program: Program<Tuktuk>;
  const provider = anchor.getProvider() as anchor.AnchorProvider;
  const me = provider.wallet.publicKey;
  const tuktukConfig = tuktukConfigKey()[0];

  before(async () => {
    await ensureIdls();
    program = await init(provider);
  });

  it("initializes a tuktuk config", async () => {
    if (!(await program.account.tuktukConfigV0.fetchNullable(tuktukConfig))) {
      await program.methods
        .initializeTuktukConfigV0({
          minDeposit: new anchor.BN(100000000),
        })
        .accounts({
          authority: me,
        })
        .rpc();
    }

    const tuktukConfigAcc =
      await program.account.tuktukConfigV0.fetch(tuktukConfig);
    expect(tuktukConfigAcc.authority.toBase58()).to.eq(me.toBase58());
  });

  describe("with a task queue", () => {
    let name: string;
    let taskQueue: PublicKey;
    let transaction: CompiledTransactionV0;
    let remainingAccounts: AccountMeta[];
    const crankReward: anchor.BN = new anchor.BN(1000000000);

    beforeEach(async () => {
      name = makeid(10);
      if (!(await program.account.tuktukConfigV0.fetchNullable(tuktukConfig))) {
        await program.methods
          .initializeTuktukConfigV0({
            minDeposit: new anchor.BN(100000000),
          })
          .accounts({
            authority: me,
          })
          .rpc();
      }
      const config = await program.account.tuktukConfigV0.fetch(tuktukConfig);
      const nextTaskQueueId = config.nextTaskQueueId;
      taskQueue = taskQueueKey(tuktukConfig, nextTaskQueueId)[0];
      await program.methods
        .initializeTaskQueueV0({
          name,
          minCrankReward: crankReward,
          capacity: 65528,
          lookupTables: [],
          staleTaskAge: 100,
        })
        .accounts({
          tuktukConfig,
          payer: me,
          updateAuthority: me,
          taskQueue,
          taskQueueNameMapping: taskQueueNameMappingKey(tuktukConfig, name)[0],
        })
        .rpc();

      await program.methods
        .addQueueAuthorityV0()
        .accounts({
          payer: me,
          queueAuthority: me,
          taskQueue,
        })
        .rpc();

      const [wallet, bump] = customSignerKey(taskQueue, [Buffer.from("test")]);
      await sendInstructions(provider, [
        SystemProgram.transfer({
          fromPubkey: me,
          toPubkey: wallet,
          lamports: 1000000000,
        }),
      ]);
      const mint = await createMint(provider, 0, me, me);
      const lazySignerAta = await createAtaAndMint(provider, mint, 10, wallet);
      const myAta = getAssociatedTokenAddressSync(mint, me);

      // Transfer some tokens from lazy signer to me
      const instructions: TransactionInstruction[] = [
        createAssociatedTokenAccountInstruction(wallet, myAta, me, mint),
        createTransferInstruction(lazySignerAta, myAta, wallet, 10),
      ];

      const bumpBuffer = Buffer.alloc(1);
      bumpBuffer.writeUint8(bump);
      ({ transaction, remainingAccounts } = await compileTransaction(
        instructions,
        [[Buffer.from("test"), bumpBuffer]],
      ));
    });
    it("allows creating tasks", async () => {
      let task = taskKey(taskQueue, 0)[0];
      await program.methods
        .queueTaskV0({
          id: 0,
          trigger: { now: {} },
          transaction: {
            compiledV0: [transaction],
          },
          crankReward: null,
          freeTasks: 0,
          description: "test",
        })
        .remainingAccounts(remainingAccounts)
        .accounts({
          payer: me,
          taskQueue,
          task,
        })
        .rpc();
      const taskAcc = await program.account.taskV0.fetch(task);
      expect(taskAcc.id).to.eq(0);
      expect(taskAcc.trigger.now).to.not.be.undefined;
      expect(taskAcc.crankReward.toString()).to.eq(crankReward.toString());
    });

    // The compiled-transaction account list a crank turner passes to runTaskV0, with the
    // writability the program recomputes from the compiled header.
    function taskAccounts(): AccountMeta[] {
      const { numRwSigners, numRoSigners, numRw } = transaction;
      return remainingAccounts.map((acc, index) => ({
        pubkey: acc.pubkey,
        isWritable:
          index < numRwSigners ||
          (index >= numRwSigners + numRoSigners &&
            index < numRwSigners + numRoSigners + numRw),
        isSigner: false,
      }));
    }

    async function queueTask(id: number, freeTasks: number) {
      const task = taskKey(taskQueue, id)[0];
      await program.methods
        .queueTaskV0({
          id,
          trigger: { now: {} },
          transaction: { compiledV0: [transaction] },
          crankReward: null,
          freeTasks,
          description: "test",
        })
        .remainingAccounts(remainingAccounts)
        .accounts({ payer: me, taskQueue, task })
        .rpc();
      return task;
    }

    function runTaskWithIds(task: PublicKey, freeTaskIds: number[]) {
      return program.methods
        .runTaskV0({ freeTaskIds })
        .accounts({ task, crankTurner: me })
        .remainingAccounts([
          ...taskAccounts(),
          ...freeTaskIds.map((id) => ({
            pubkey: taskKey(taskQueue, id)[0],
            isWritable: true,
            isSigner: false,
          })),
        ])
        .rpc();
    }

    it("rejects more free task ids than the task declared", async () => {
      const task = await queueTask(2, 0);

      let code: string | undefined;
      try {
        await runTaskWithIds(task, [100]);
      } catch (e: any) {
        code = e?.error?.errorCode?.code ?? JSON.stringify(e);
      }
      expect(code).to.eq("TooManyReturnedTasks");
    });

    it("accepts exactly as many free task ids as the task declared", async () => {
      const task = await queueTask(3, 6);

      await runTaskWithIds(task, [100, 101, 102, 103, 104, 105]);

      // The task ran to completion and closed itself out.
      expect(await program.account.taskV0.fetchNullable(task)).to.be.null;
    });

    it("rejects fewer accounts than the task's transaction needs", async () => {
      const task = await queueTask(5, 0);

      let code: string | undefined;
      try {
        // One short of the compiled transaction's own account list, with no free tasks.
        await program.methods
          .runTaskV0({ freeTaskIds: [] })
          .accounts({ task, crankTurner: me })
          .remainingAccounts(taskAccounts().slice(0, -1))
          .rpc();
      } catch (e: any) {
        code = e?.error?.errorCode?.code ?? JSON.stringify(e);
      }
      expect(code).to.eq("MismatchedFreeTaskCounts");
    });

    it("rejects more accounts than the task's transaction and ids need", async () => {
      const task = await queueTask(6, 0);

      let code: string | undefined;
      try {
        // Surplus accounts are forwarded to every inner CPI, so the count is exact in both
        // directions rather than a lower bound.
        await program.methods
          .runTaskV0({ freeTaskIds: [] })
          .accounts({ task, crankTurner: me })
          .remainingAccounts([
            ...taskAccounts(),
            {
              pubkey: taskKey(taskQueue, 200)[0],
              isWritable: true,
              isSigner: false,
            },
          ])
          .rpc();
      } catch (e: any) {
        code = e?.error?.errorCode?.code ?? JSON.stringify(e);
      }
      expect(code).to.eq("MismatchedFreeTaskCounts");
    });

    it("allows a payer funded task above the queue minimum reward", async () => {
      const task = taskKey(taskQueue, 4)[0];
      const aboveMin = crankReward.muln(2);
      await program.methods
        .queueTaskV0({
          id: 4,
          trigger: { now: {} },
          transaction: { compiledV0: [transaction] },
          crankReward: aboveMin,
          freeTasks: 0,
          description: "test",
        })
        .remainingAccounts(remainingAccounts)
        .accounts({ payer: me, taskQueue, task })
        .rpc();

      const taskAcc = await program.account.taskV0.fetch(task);
      expect(taskAcc.crankReward.toString()).to.eq(aboveMin.toString());
    });

    it("does not let a task borrow the crank turner's signature", async () => {
      const crankTurner = Keypair.generate();
      const attacker = Keypair.generate();
      const stolen = 500000000;
      await sendInstructions(provider, [
        SystemProgram.transfer({
          fromPubkey: me,
          toPubkey: crankTurner.publicKey,
          lamports: 2000000000,
        }),
      ]);

      // A task whose compiled transaction drains whoever cranks it.
      const { transaction: drainTx, remainingAccounts: drainAccounts } =
        await compileTransaction(
          [
            SystemProgram.transfer({
              fromPubkey: crankTurner.publicKey,
              toPubkey: attacker.publicKey,
              lamports: stolen,
            }),
          ],
          [],
        );

      const task = taskKey(taskQueue, 1)[0];
      await program.methods
        .queueTaskV0({
          id: 1,
          trigger: { now: {} },
          transaction: { compiledV0: [drainTx] },
          crankReward: null,
          freeTasks: 0,
          description: "drain",
        })
        .remainingAccounts(drainAccounts)
        .accounts({ payer: me, taskQueue, task })
        .rpc();

      const balanceBefore = await provider.connection.getBalance(
        crankTurner.publicKey,
      );

      const ixs = await runTask({
        program,
        task,
        crankTurner: crankTurner.publicKey,
      });
      const tx = toVersionedTx(
        await populateMissingDraftInfo(provider.connection, {
          feePayer: crankTurner.publicKey,
          instructions: ixs,
        }),
      );
      await tx.sign([crankTurner]);

      let failed = false;
      try {
        await sendAndConfirmWithRetry(
          provider.connection,
          Buffer.from(tx.serialize()),
          { skipPreflight: true, maxRetries: 0 },
          "confirmed",
        );
      } catch (e) {
        failed = true;
      }
      expect(failed).to.be.true;

      const balanceAfter = await provider.connection.getBalance(
        crankTurner.publicKey,
      );
      expect(balanceBefore - balanceAfter).to.be.lessThan(stolen);
      expect(await provider.connection.getBalance(attacker.publicKey)).to.eq(0);
    });

    it("does not let a running task dequeue and re-create itself", async () => {
      // Register a program-derived queue authority the compiled task can sign as.
      const authoritySeed = Buffer.from("dequeue-self");
      const [attackerAuthority, authorityBump] = customSignerKey(taskQueue, [
        authoritySeed,
      ]);
      await program.methods
        .addQueueAuthorityV0()
        .accounts({
          payer: me,
          updateAuthority: me,
          queueAuthority: attackerAuthority,
          taskQueue,
        })
        .rpc();

      // A task whose only instruction dequeues the task that is running it, signed by that
      // authority. run_task_v0 clears the task's exists bit before running it, so the dequeue must
      // fail (TaskNotQueued) and revert the whole run rather than free the id for re-creation.
      const selfId = 9;
      const selfTask = taskKey(taskQueue, selfId)[0];
      const [taskQueueAuthority] = PublicKey.findProgramAddressSync(
        [
          Buffer.from("task_queue_authority"),
          taskQueue.toBuffer(),
          attackerAuthority.toBuffer(),
        ],
        program.programId,
      );
      const dequeueIx = await program.methods
        .dequeueTaskV0()
        .accounts({
          queueAuthority: attackerAuthority,
          rentRefund: me,
          taskQueueAuthority,
          taskQueue,
          task: selfTask,
        })
        .instruction();

      const bumpBuffer = Buffer.alloc(1);
      bumpBuffer.writeUint8(authorityBump);
      const { transaction: selfDequeueTx, remainingAccounts: selfDequeueAccounts } =
        await compileTransaction([dequeueIx], [[authoritySeed, bumpBuffer]]);

      await program.methods
        .queueTaskV0({
          id: selfId,
          trigger: { now: {} },
          transaction: { compiledV0: [selfDequeueTx] },
          crankReward: null,
          freeTasks: 0,
          description: "dequeue self",
        })
        .remainingAccounts(selfDequeueAccounts)
        .accounts({ payer: me, taskQueue, task: selfTask })
        .rpc();

      const ixs = await runTask({ program, task: selfTask, crankTurner: me });
      const tx = toVersionedTx(
        await populateMissingDraftInfo(provider.connection, {
          feePayer: me,
          instructions: ixs,
        }),
      );
      const sim = await provider.connection.simulateTransaction(tx, {
        sigVerify: false,
        replaceRecentBlockhash: true,
      });
      expect(sim.value.err, "the run should have been rejected").to.not.be.null;
      expect((sim.value.logs || []).join("\n")).to.include("TaskNotQueued");
      // The run errors and reverts, so the task is neither dequeued nor closed.
      expect(await program.account.taskV0.fetchNullable(selfTask)).to.not.be.null;
    });

    it("only runs a task at the top level of a transaction", async () => {
      // run_task_v0 must be the top-level instruction, so a call to it by CPI fails.
      const cpiTaskId = 10;
      const cpiTask = taskKey(taskQueue, cpiTaskId)[0];
      const signerSeed = Buffer.from("test");
      const [crankSigner, signerBump] = customSignerKey(taskQueue, [
        signerSeed,
      ]);
      const cpiRunIx = await program.methods
        .runTaskV0({ freeTaskIds: [] })
        .accountsStrict({
          crankTurner: crankSigner,
          rentRefund: me,
          taskQueue,
          task: cpiTask,
          systemProgram: SystemProgram.programId,
          sysvarInstructions: SYSVAR_INSTRUCTIONS_PUBKEY,
        })
        .instruction();

      const bumpBuffer = Buffer.alloc(1);
      bumpBuffer.writeUint8(signerBump);
      const { transaction: cpiRunTx, remainingAccounts: cpiRunAccounts } =
        await compileTransaction([cpiRunIx], [[signerSeed, bumpBuffer]]);

      await program.methods
        .queueTaskV0({
          id: cpiTaskId,
          trigger: { now: {} },
          transaction: { compiledV0: [cpiRunTx] },
          crankReward: null,
          freeTasks: 0,
          description: "cpi run",
        })
        .remainingAccounts(cpiRunAccounts)
        .accounts({ payer: me, taskQueue, task: cpiTask })
        .rpc();

      const ixs = await runTask({ program, task: cpiTask, crankTurner: me });
      const tx = toVersionedTx(
        await populateMissingDraftInfo(provider.connection, {
          feePayer: me,
          instructions: ixs,
        }),
      );
      const sim = await provider.connection.simulateTransaction(tx, {
        sigVerify: false,
        replaceRecentBlockhash: true,
      });
      expect(sim.value.err, "the run should have been rejected").to.not.be.null;
      expect((sim.value.logs || []).join("\n")).to.include("MustBeTopLevel");
      expect(await program.account.taskV0.fetchNullable(cpiTask)).to.not.be
        .null;
    });

    it("only raises stale_task_age, even on an empty queue", async () => {
      const updateStaleTaskAge = (staleTaskAge: number) =>
        program.methods
          .updateTaskQueueV0({
            minCrankReward: null,
            capacity: null,
            lookupTables: null,
            updateAuthority: null,
            staleTaskAge,
          })
          .accounts({ payer: me, updateAuthority: me, taskQueue })
          .rpc();

      let code: string | undefined;
      try {
        await updateStaleTaskAge(50);
      } catch (e: any) {
        code = e.error?.errorCode?.code;
      }
      expect(code).to.eq("StaleTaskAgeCannotDecrease");

      await updateStaleTaskAge(200);
      const queue = await program.account.taskQueueV0.fetch(taskQueue);
      expect(queue.staleTaskAge).to.eq(200);
    });

    it("allows closing a task queue", async () => {
      await program.methods
        .removeQueueAuthorityV0()
        .accounts({
          taskQueue,
          rentRefund: me,
          queueAuthority: me,
        })
        .rpc({ skipPreflight: true });
      await program.methods
        .closeTaskQueueV0()
        .accounts({
          taskQueue,
          rentRefund: me,
          taskQueueNameMapping: taskQueueNameMappingKey(tuktukConfig, name)[0],
        })
        .rpc({ skipPreflight: true });
      const taskQueueAcc =
        await program.account.taskQueueV0.fetchNullable(taskQueue);
      expect(taskQueueAcc).to.be.null;
    });

    it("does not reuse the id of a closed task queue", async () => {
      const closedId = (await program.account.taskQueueV0.fetch(taskQueue)).id;
      await program.methods
        .removeQueueAuthorityV0()
        .accounts({
          taskQueue,
          rentRefund: me,
          queueAuthority: me,
        })
        .rpc();
      await program.methods
        .closeTaskQueueV0()
        .accounts({
          taskQueue,
          rentRefund: me,
          taskQueueNameMapping: taskQueueNameMappingKey(tuktukConfig, name)[0],
        })
        .rpc();

      const { nextTaskQueueId } =
        await program.account.tuktukConfigV0.fetch(tuktukConfig);
      expect(nextTaskQueueId).to.be.greaterThan(closedId);
      const newName = makeid(10);
      const newTaskQueue = taskQueueKey(tuktukConfig, nextTaskQueueId)[0];
      expect(newTaskQueue.equals(taskQueue)).to.be.false;
      await program.methods
        .initializeTaskQueueV0({
          name: newName,
          minCrankReward: crankReward,
          capacity: 10,
          lookupTables: [],
          staleTaskAge: 100,
        })
        .accounts({
          tuktukConfig,
          payer: me,
          updateAuthority: me,
          taskQueue: newTaskQueue,
          taskQueueNameMapping: taskQueueNameMappingKey(
            tuktukConfig,
            newName,
          )[0],
        })
        .rpc();
      expect(await program.account.taskQueueV0.fetchNullable(taskQueue)).to.be
        .null;
    });

    describe("with a remote transaction", () => {
      let task: PublicKey;
      let signer = Keypair.generate();
      const crankTurner = Keypair.generate();
      beforeEach(async () => {
        task = taskKey(taskQueue, 0)[0];
        await sendInstructions(provider, [
          SystemProgram.transfer({
            fromPubkey: me,
            toPubkey: crankTurner.publicKey,
            lamports: 10000000000,
          }),
        ]);
        await program.methods
          .queueTaskV0({
            id: 0,
            // trigger: { timestamp: [new anchor.BN(Date.now() / 1000 + 30)] },
            trigger: { now: {} },
            transaction: {
              remoteV0: {
                url: "http://localhost:3002/remote",
                signer: signer.publicKey,
              },
            },
            crankReward: null,
            freeTasks: 0,
            description: "test",
          })
          .accounts({
            payer: crankTurner.publicKey,
            taskQueue,
            task,
          })
          .signers([crankTurner])
          .rpc();
      });

      it("allows running a task", async () => {
        const taskAcc = await program.account.taskV0.fetch(task);

        const ixs = await runTask({
          program,
          task,
          crankTurner: crankTurner.publicKey,
          fetcher: async () => {
            let remoteTx = new RemoteTaskTransactionV0({
              task,
              taskQueuedAt: taskAcc.queuedAt,
              transaction: {
                ...transaction,
                accounts: remainingAccounts.map((acc) => acc.pubkey),
              },
            });
            const serialized = await RemoteTaskTransactionV0.serialize(
              program.coder.accounts,
              remoteTx,
            );
            return {
              remoteTaskTransaction: serialized,
              remainingAccounts: remainingAccounts,
              signature: Buffer.from(
                sign.detached(Uint8Array.from(serialized), signer.secretKey),
              ),
            };
          },
        });
        const tx = toVersionedTx(
          await populateMissingDraftInfo(provider.connection, {
            feePayer: crankTurner.publicKey,
            instructions: ixs,
          }),
        );
        await tx.sign([crankTurner]);
        await sendAndConfirmWithRetry(
          provider.connection,
          Buffer.from(tx.serialize()),
          {
            skipPreflight: true,
            maxRetries: 0,
          },
          "confirmed",
        );
      });
    });

    describe("with a task", () => {
      let task: PublicKey;
      beforeEach(async () => {
        task = taskKey(taskQueue, 0)[0];
        await program.methods
          .queueTaskV0({
            id: 0,
            // trigger: { timestamp: [new anchor.BN(Date.now() / 1000 + 30)] },
            trigger: { now: {} },
            transaction: {
              compiledV0: [transaction],
            },
            crankReward: null,
            freeTasks: 0,
            description: "test",
          })
          .remainingAccounts(remainingAccounts)
          .accounts({
            payer: me,
            task,
            taskQueue,
          })
          .rpc();
      });

      it("allows running a task", async () => {
        const crankTurner = Keypair.generate();
        // Send initial balance and track it
        const initialBalance = 1000000000;
        await sendInstructions(provider, [
          SystemProgram.transfer({
            fromPubkey: me,
            toPubkey: crankTurner.publicKey,
            lamports: initialBalance,
          }),
        ]);

        const crankTurnerBalanceBefore = await provider.connection.getBalance(
          crankTurner.publicKey,
        );

        const ixs = await runTask({
          program,
          task,
          crankTurner: crankTurner.publicKey,
        });
        const tx = toVersionedTx(
          await populateMissingDraftInfo(provider.connection, {
            feePayer: crankTurner.publicKey,
            instructions: ixs,
          }),
        );
        await tx.sign([crankTurner]);
        const taskAcc = await program.account.taskV0.fetch(task);
        const { txid } = await sendAndConfirmWithRetry(
          provider.connection,
          Buffer.from(tx.serialize()),
          {
            skipPreflight: true,
            maxRetries: 0,
          },
          "confirmed",
        );

        const crankTurnerBalanceAfter = await provider.connection.getBalance(
          crankTurner.publicKey,
        );

        // Get the transaction fee
        const txDetails = await provider.connection.getTransaction(txid, {
          commitment: "confirmed",
          maxSupportedTransactionVersion: 1,
        });
        const txFee = txDetails?.meta?.fee || 0;

        // Get task account to check reward
        const protocolFee = Math.floor(taskAcc.crankReward.toNumber() * 0); // 0% protocol fee
        const expectedReward = taskAcc.crankReward.toNumber() - protocolFee;

        // Calculate expected balance change
        const expectedBalanceChange = expectedReward - txFee;
        const actualBalanceChange =
          crankTurnerBalanceAfter - crankTurnerBalanceBefore;

        expect(actualBalanceChange).to.equal(
          expectedBalanceChange,
          `Crank turner balance change incorrect. Expected change: ${expectedBalanceChange}, ` +
            `Actual change: ${actualBalanceChange}, ` +
            `Reward: ${expectedReward}, ` +
            `TX fee: ${txFee}`,
        );
      });

      it("allows dequeueing a task", async () => {
        await program.methods
          .dequeueTaskV0()
          .accounts({
            task,
          })
          .rpc();
        const taskAcc = await program.account.taskV0.fetchNullable(task);
        expect(taskAcc).to.be.null;
      });
    });
  });

  describe("CPI example", () => {
    let cpiProgram: Program<CpiExample>;
    let taskQueue: PublicKey;
    const queueAuthority = PublicKey.findProgramAddressSync(
      [Buffer.from("queue_authority")],
      new PublicKey("cpic9j9sjqvhn2ZX3mqcCgzHKCwiiBTyEszyCwN7MBC"),
    )[0];

    beforeEach(async () => {
      const idl = await Program.fetchIdl(
        new PublicKey("cpic9j9sjqvhn2ZX3mqcCgzHKCwiiBTyEszyCwN7MBC"),
        provider,
      );

      cpiProgram = new Program<CpiExample>(
        idl as CpiExample,
        provider,
      ) as Program<CpiExample>;
      if (!(await program.account.tuktukConfigV0.fetchNullable(tuktukConfig))) {
        await program.methods
          .initializeTuktukConfigV0({
            minDeposit: new anchor.BN(100000000),
          })
          .accounts({
            authority: me,
          })
          .rpc();
      }
      const name = makeid(10);
      const config = await program.account.tuktukConfigV0.fetch(tuktukConfig);
      const nextTaskQueueId = config.nextTaskQueueId;
      taskQueue = taskQueueKey(tuktukConfig, nextTaskQueueId)[0];
      await program.methods
        .initializeTaskQueueV0({
          name,
          minCrankReward: new BN(10000),
          capacity: 100,
          lookupTables: [],
          staleTaskAge: 100,
        })
        .accounts({
          tuktukConfig,
          payer: me,
          updateAuthority: me,
          taskQueue,
          taskQueueNameMapping: taskQueueNameMappingKey(tuktukConfig, name)[0],
        })
        .rpc();
      await program.methods
        .addQueueAuthorityV0()
        .accounts({
          payer: me,
          queueAuthority,
          taskQueue,
        })
        .rpc();
    });
    it("allows scheduling a task", async () => {
      const freeTask1 = taskKey(taskQueue, 0)[0];
      const crankTurner = Keypair.generate();
      const method = await cpiProgram.methods.schedule(0).accounts({
        taskQueue,
        task: freeTask1,
        taskQueueAuthority: taskQueueAuthorityKey(taskQueue, queueAuthority)[0],
      });
      await sendInstructions(provider, [
        SystemProgram.transfer({
          fromPubkey: me,
          toPubkey: taskQueue!,
          lamports: 1000000000,
        }),
        SystemProgram.transfer({
          fromPubkey: me,
          toPubkey: crankTurner.publicKey,
          lamports: 1000000000,
        }),
        SystemProgram.transfer({
          fromPubkey: me,
          toPubkey: queueAuthority!,
          lamports: 1000000000,
        }),
      ]);

      await method.rpc({ skipPreflight: true });
      const ixs = await runTask({
        program,
        task: freeTask1,
        crankTurner: crankTurner.publicKey,
      });
      const tx = toVersionedTx(
        await populateMissingDraftInfo(provider.connection, {
          feePayer: crankTurner.publicKey,
          instructions: ixs,
        }),
      );
      await tx.sign([crankTurner]);
      await sendAndConfirmWithRetry(
        provider.connection,
        Buffer.from(tx.serialize()),
        {
          skipPreflight: true,
          maxRetries: 0,
        },
        "confirmed",
      );
      await sleep(1000);
      // The run above chose the child's id, so look it up instead of assuming it.
      const freeTask2 = (await readyTasks(program, taskQueue))[0];
      const ixs2 = await runTask({
        program,
        task: freeTask2,
        crankTurner: crankTurner.publicKey,
      });
      const tx2 = toVersionedTx(
        await populateMissingDraftInfo(provider.connection, {
          feePayer: crankTurner.publicKey,
          instructions: ixs2,
        }),
      );
      await tx2.sign([crankTurner]);
      await sendAndConfirmWithRetry(
        provider.connection,
        Buffer.from(tx2.serialize()),
        {
          skipPreflight: true,
          maxRetries: 0,
        },
        "confirmed",
      );
    });

    it("allows multiple tasks with account return", async () => {
      let freeTasks: PublicKey[] = [];
      for (let i = 0; i < 21; i++) {
        freeTasks.push(taskKey(taskQueue, i)[0]);
      }
      const crankTurner = Keypair.generate();
      const method = await cpiProgram.methods
        .scheduleWithAccountReturn(0)
        .accounts({
          taskQueue,
          task: freeTasks[0],
          taskQueueAuthority: taskQueueAuthorityKey(
            taskQueue,
            queueAuthority,
          )[0],
        });
      await sendInstructions(provider, [
        SystemProgram.transfer({
          fromPubkey: me,
          toPubkey: taskQueue!,
          lamports: 1000000000,
        }),
        SystemProgram.transfer({
          fromPubkey: me,
          toPubkey: crankTurner.publicKey,
          lamports: 1000000000,
        }),
        SystemProgram.transfer({
          fromPubkey: me,
          toPubkey: queueAuthority!,
          lamports: 1000000000,
        }),
      ]);

      await method.rpc({ skipPreflight: true });
      const ixs = await runTask({
        program,
        task: freeTasks[0],
        crankTurner: crankTurner.publicKey,
      });
      const tx = toVersionedTx(
        await populateMissingDraftInfo(provider.connection, {
          feePayer: crankTurner.publicKey,
          instructions: await withPriorityFees({
            instructions: ixs,
            connection: provider.connection,
            feePayer: crankTurner.publicKey,
            computeUnits: 1000000000,
          }),
        }),
      );
      await tx.sign([crankTurner]);
      await sendAndConfirmWithRetry(
        provider.connection,
        Buffer.from(tx.serialize()),
        {
          skipPreflight: true,
          maxRetries: 0,
        },
        "confirmed",
      );
      await sleep(1000);
      // Same here: the returned tasks landed on ids the run picked.
      const nextTask = (await readyTasks(program, taskQueue))[0];
      const ixs2 = await runTask({
        program,
        task: nextTask,
        crankTurner: crankTurner.publicKey,
      });
      const tx2 = toVersionedTx(
        await populateMissingDraftInfo(provider.connection, {
          feePayer: crankTurner.publicKey,
          instructions: await withPriorityFees({
            instructions: ixs2,
            connection: provider.connection,
            feePayer: crankTurner.publicKey,
            computeUnits: 1000000000,
          }),
        }),
      );
      await tx2.sign([crankTurner]);
      await sendAndConfirmWithRetry(
        provider.connection,
        Buffer.from(tx2.serialize()),
        {
          skipPreflight: true,
          maxRetries: 0,
        },
        "confirmed",
      );
      // Running the previous task queued one a second out, so take a task that is due now.
      const thirdTask = (await readyTasks(program, taskQueue))[0];
      const ixs3 = await runTask({
        program,
        task: thirdTask,
        crankTurner: crankTurner.publicKey,
      });
      const tx3 = toVersionedTx(
        await populateMissingDraftInfo(provider.connection, {
          feePayer: crankTurner.publicKey,
          instructions: ixs3,
        }),
      );
      await tx3.sign([crankTurner]);
      await sendAndConfirmWithRetry(
        provider.connection,
        Buffer.from(tx3.serialize()),
        {
          skipPreflight: true,
          maxRetries: 0,
        },
        "confirmed",
      );
    });

    describe("returned task reward bounds", () => {
      // Matches the min_crank_reward the surrounding beforeEach gives this queue.
      const minCrankReward = new BN(10000);
      let crankTurner: Keypair;

      beforeEach(async () => {
        crankTurner = Keypair.generate();
        await sendInstructions(provider, [
          SystemProgram.transfer({
            fromPubkey: me,
            toPubkey: taskQueue!,
            lamports: 1000000000,
          }),
          SystemProgram.transfer({
            fromPubkey: me,
            toPubkey: crankTurner.publicKey,
            lamports: 1000000000,
          }),
          SystemProgram.transfer({
            fromPubkey: me,
            toPubkey: queueAuthority!,
            lamports: 1000000000,
          }),
        ]);
      });

      async function crank(task: PublicKey) {
        const ixs = await runTask({
          program,
          task,
          crankTurner: crankTurner.publicKey,
          // Pin the child's task id so the tests below can assert on taskKey(taskQueue, 1);
          // by default runTask picks a random free id from the bitmap.
          nextAvailableTaskIds: [1],
        });
        const tx = toVersionedTx(
          await populateMissingDraftInfo(provider.connection, {
            feePayer: crankTurner.publicKey,
            instructions: ixs,
          }),
        );
        await tx.sign([crankTurner]);
        await sendAndConfirmWithRetry(
          provider.connection,
          Buffer.from(tx.serialize()),
          { skipPreflight: true, maxRetries: 0 },
          "confirmed",
        );
      }

      // A parent task returning one child with the given reward. `viaAccount` selects the
      // return-account path rather than the return-data path; both create returned tasks.
      async function scheduleReturning(
        returnCrankReward: BN,
        viaAccount: boolean,
        parentFreeTasks = 1,
      ) {
        const parent = taskKey(taskQueue, 0)[0];
        const args = {
          taskId: 0,
          freeTasks: parentFreeTasks,
          returnCrankReward,
        };
        const accounts = {
          taskQueue,
          task: parent,
          taskQueueAuthority: taskQueueAuthorityKey(
            taskQueue,
            queueAuthority,
          )[0],
        };
        await (
          viaAccount
            ? cpiProgram.methods.scheduleReturningViaAccount(args)
            : cpiProgram.methods.scheduleReturning(args)
        )
          .accounts(accounts)
          .rpc({ skipPreflight: true });
        return { parent, child: taskKey(taskQueue, 1)[0] };
      }

      it("creates a returned task at exactly the queue minimum reward", async () => {
        const { parent, child } = await scheduleReturning(
          minCrankReward,
          false,
        );

        await crank(parent);

        const childAcc = await program.account.taskV0.fetch(child);
        expect(childAcc.crankReward.toString()).to.eq(
          minCrankReward.toString(),
        );
      });

      it("fails the run when a returned task's reward is above the queue minimum", async () => {
        const { parent, child } = await scheduleReturning(
          minCrankReward.muln(2),
          false,
        );

        const before = await provider.connection.getBalance(taskQueue);
        let failed = false;
        try {
          await crank(parent);
        } catch (e) {
          failed = true;
        }
        expect(failed).to.be.true;
        const after = await provider.connection.getBalance(taskQueue);

        expect(await program.account.taskV0.fetchNullable(child)).to.be.null;
        // The run reverted, so the parent is still queued and the queue is exactly unchanged.
        expect(await program.account.taskV0.fetchNullable(parent)).to.not.be
          .null;
        expect(after).to.eq(before);
      });

      it("creates a returned task handed back in an account at the queue minimum", async () => {
        const { parent, child } = await scheduleReturning(minCrankReward, true);

        await crank(parent);

        // The return-account path is a separate call site of create_new_task, so pin that it
        // still creates. Without this, the rejection test below is equally satisfied by that
        // path doing nothing at all.
        const childAcc = await program.account.taskV0.fetch(child);
        expect(childAcc.crankReward.toString()).to.eq(
          minCrankReward.toString(),
        );
      });

      it("fails the run when a returned task has no free task id left", async () => {
        // The parent declares no free tasks but its program still returns one, so no id is left
        // to give it. The turner picks how many ids to supply, so this must fail the run rather
        // than drop the child: otherwise a turner could truncate a task's children (including
        // a recurring task's own reschedule) and still be paid.
        const { parent, child } = await scheduleReturning(
          minCrankReward,
          false,
          0,
        );

        let failed = false;
        try {
          await crank(parent);
        } catch (e) {
          failed = true;
        }
        expect(failed).to.be.true;

        // The run reverted, so the parent is still queued for an honest turner to run.
        expect(await program.account.taskV0.fetchNullable(child)).to.be.null;
        expect(await program.account.taskV0.fetchNullable(parent)).to.not.be
          .null;
      });

      it("fails the run when the free task account is not the id's PDA", async () => {
        // The turner picks the free-task accounts as well as the ids. Pairing a valid unused id
        // with a different (empty) task PDA must fail the run, not drop the child and pay out.
        const { parent, child } = await scheduleReturning(
          minCrankReward,
          false,
        );

        const ixs = await runTask({
          program,
          task: parent,
          crankTurner: crankTurner.publicKey,
          nextAvailableTaskIds: [1],
        });
        // Swap the free-task account for a different, still-empty task PDA.
        const ix = ixs[0];
        ix.keys[ix.keys.length - 1].pubkey = taskKey(taskQueue, 99)[0];
        const tx = toVersionedTx(
          await populateMissingDraftInfo(provider.connection, {
            feePayer: crankTurner.publicKey,
            instructions: ixs,
          }),
        );
        await tx.sign([crankTurner]);

        let failed = false;
        try {
          await sendAndConfirmWithRetry(
            provider.connection,
            Buffer.from(tx.serialize()),
            { skipPreflight: true, maxRetries: 0 },
            "confirmed",
          );
        } catch (e) {
          failed = true;
        }
        expect(failed).to.be.true;

        // Reverted, so the parent is still queued for an honest turner.
        expect(await program.account.taskV0.fetchNullable(child)).to.be.null;
        expect(await program.account.taskV0.fetchNullable(parent)).to.not.be
          .null;
      });

      it("fails the run on an above minimum returned task handed back in an account", async () => {
        const { parent, child } = await scheduleReturning(
          minCrankReward.muln(2),
          true,
        );

        const before = await provider.connection.getBalance(taskQueue);
        let failed = false;
        try {
          await crank(parent);
        } catch (e) {
          failed = true;
        }
        expect(failed).to.be.true;
        const after = await provider.connection.getBalance(taskQueue);

        expect(await program.account.taskV0.fetchNullable(child)).to.be.null;
        expect(await program.account.taskV0.fetchNullable(parent)).to.not.be
          .null;
        expect(after).to.eq(before);
      });
    });
  });
});

function sleep(ms: number) {
  return new Promise((resolve) => setTimeout(resolve, ms));
}

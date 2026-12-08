use std::{marker::Send, sync::Arc};

use anchor_lang::AccountDeserialize;
use futures::{stream, StreamExt, TryFutureExt, TryStreamExt};
use itertools::Itertools;
pub use solana_client::nonblocking::rpc_client::RpcClient as SolanaRpcClient;
use solana_sdk::{
    account::Account, address_lookup_table::state::AddressLookupTable,
    message::AddressLookupTableAccount, pubkey::Pubkey,
};

use crate::error::Error;

#[derive(Clone)]
pub struct Client {
    pub solana_client: Arc<SolanaRpcClient>,
}

#[async_trait::async_trait]
pub trait GetAccount {
    async fn account(&self, pubkey: &Pubkey) -> Result<Option<Account>, Error>;
    async fn accounts(&self, pubkeys: &[Pubkey]) -> Result<Vec<(Pubkey, Option<Account>)>, Error>;
}

#[async_trait::async_trait]
pub trait GetAnchorAccount: GetAccount {
    async fn anchor_account<T: AccountDeserialize>(
        &self,
        pubkey: &Pubkey,
    ) -> Result<Option<T>, Error>;
    async fn anchor_accounts<T: AccountDeserialize + Send>(
        &self,
        pubkeys: &[Pubkey],
    ) -> Result<Vec<(Pubkey, Option<T>)>, Error>;
}

#[async_trait::async_trait]
impl GetAccount for SolanaRpcClient {
    async fn account(&self, pubkey: &Pubkey) -> Result<Option<Account>, Error> {
        self.get_account_with_commitment(pubkey, self.commitment())
            .map_ok(|response| response.value)
            .map_err(Error::from)
            .await
    }
    async fn accounts(&self, pubkeys: &[Pubkey]) -> Result<Vec<(Pubkey, Option<Account>)>, Error> {
        async fn get_accounts(
            client: &SolanaRpcClient,
            pubkeys: &[Pubkey],
        ) -> Result<Vec<(Pubkey, Option<Account>)>, Error> {
            let accounts = client.get_multiple_accounts(pubkeys).await?;
            Ok(pubkeys.iter().cloned().zip(accounts).collect_vec())
        }

        stream::iter(pubkeys.to_vec())
            .chunks(100)
            .map(|key_chunk| async move { get_accounts(self, &key_chunk).await })
            .buffered(5)
            .try_concat()
            .await
    }
}

#[async_trait::async_trait]
pub trait LookupTableResolver {
    async fn resolve_lookup_tables(
        &self,
        lookup_tables: Vec<Pubkey>,
    ) -> Result<Vec<AddressLookupTableAccount>, Error>;
}

#[async_trait::async_trait]
impl LookupTableResolver for SolanaRpcClient {
    async fn resolve_lookup_tables(
        &self,
        lookup_tables: Vec<Pubkey>,
    ) -> Result<Vec<AddressLookupTableAccount>, Error> {
        let accounts = self.get_multiple_accounts(&lookup_tables).await?;
        Ok(accounts
            .into_iter()
            .zip(lookup_tables.iter())
            .filter_map(|(maybe_acc, pubkey)| {
                maybe_acc.map(|acc| {
                    let lut = AddressLookupTable::deserialize(&acc.data).map_err(Error::from)?;
                    Ok(AddressLookupTableAccount {
                        key: *pubkey,
                        addresses: lut.addresses.to_vec(),
                    })
                })
            })
            .collect::<Result<Vec<_>, Error>>()?)
    }
}

/// Decodes an account that exists on chain. An account with no data has no
/// state to decode, so it reads as `None`, the same as a missing account.
fn decode_anchor_account<T: AccountDeserialize>(account: Account) -> Result<Option<T>, Error> {
    if account.data.is_empty() {
        return Ok(None);
    }
    T::try_deserialize(&mut account.data.as_ref())
        .map(Some)
        .map_err(Error::from)
}

#[async_trait::async_trait]
impl GetAnchorAccount for SolanaRpcClient {
    async fn anchor_account<T: AccountDeserialize>(
        &self,
        pubkey: &Pubkey,
    ) -> Result<Option<T>, Error> {
        self.account(pubkey)
            .and_then(|maybe_account| async move {
                maybe_account
                    .map(decode_anchor_account::<T>)
                    .transpose()
                    .map(Option::flatten)
            })
            .await
    }

    async fn anchor_accounts<T: AccountDeserialize + Send>(
        &self,
        pubkeys: &[Pubkey],
    ) -> Result<Vec<(Pubkey, Option<T>)>, Error> {
        self.accounts(pubkeys)
            .await?
            .into_iter()
            .map(|(pubkey, maybe_account)| {
                maybe_account
                    .map(decode_anchor_account::<T>)
                    .transpose()
                    .map(Option::flatten)
                    .map(|deser_account| (pubkey, deser_account))
            })
            .try_collect()
    }
}

#[async_trait::async_trait]
impl GetAccount for Client {
    async fn account(&self, pubkey: &Pubkey) -> Result<Option<Account>, Error> {
        self.solana_client.account(pubkey).await
    }
    async fn accounts(&self, pubkeys: &[Pubkey]) -> Result<Vec<(Pubkey, Option<Account>)>, Error> {
        self.solana_client.accounts(pubkeys).await
    }
}

#[async_trait::async_trait]
impl GetAnchorAccount for Client {
    async fn anchor_account<T: AccountDeserialize>(
        &self,
        pubkey: &Pubkey,
    ) -> Result<Option<T>, Error> {
        self.solana_client.anchor_account(pubkey).await
    }
    async fn anchor_accounts<T: AccountDeserialize + Send>(
        &self,
        pubkeys: &[Pubkey],
    ) -> Result<Vec<(Pubkey, Option<T>)>, Error> {
        self.solana_client.anchor_accounts(pubkeys).await
    }
}

#[cfg(test)]
mod tests {
    use anchor_lang::AccountSerialize;
    use tuktuk_program::TuktukConfigV0;

    use super::*;

    fn account_with(data: Vec<u8>, owner: Pubkey) -> Account {
        Account {
            lamports: 1_000_000,
            data,
            owner,
            executable: false,
            rent_epoch: 0,
        }
    }

    #[test]
    fn an_account_with_no_data_reads_as_missing() {
        let account = account_with(Vec::new(), solana_sdk::system_program::ID);

        let decoded = decode_anchor_account::<TuktukConfigV0>(account).unwrap();

        assert!(decoded.is_none());
    }

    #[test]
    fn an_account_with_state_decodes() {
        let config = TuktukConfigV0 {
            min_task_queue_id: 2,
            next_task_queue_id: 5,
            authority: Pubkey::new_unique(),
            min_deposit: 0,
            bump_seed: 255,
        };
        let mut data = Vec::new();
        config.try_serialize(&mut data).unwrap();
        let account = account_with(data, tuktuk_program::tuktuk::ID);

        let decoded = decode_anchor_account::<TuktukConfigV0>(account).unwrap();

        assert_eq!(decoded.map(|c| c.next_task_queue_id), Some(5));
    }

    #[test]
    fn an_account_with_other_state_is_an_error() {
        let account = account_with(vec![1; 16], tuktuk_program::tuktuk::ID);

        assert!(decode_anchor_account::<TuktukConfigV0>(account).is_err());
    }
}

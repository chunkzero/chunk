use chunk_contract::Deployment;
use rusqlite::{Connection, OptionalExtension, params};

use crate::{Error, Result};

pub(super) fn load(connection: &Connection) -> Result<Vec<Deployment>> {
    let mut statement = connection.prepare("SELECT contract, module FROM _chunk_deployments ORDER BY rowid")?;
    let rows = statement.query_map([], |row| Ok((row.get::<_, String>(0)?, row.get::<_, Vec<u8>>(1)?)))?;
    let mut deployments = Vec::new();
    for row in rows {
        if deployments.len() == 16 {
            return Err(Error::Corrupt("deployment retention limit"));
        }
        let (contract, module) = row?;
        let mut deployment: Deployment = serde_json::from_str(&contract).map_err(|_| {
            Error::Corrupt("stored deployment contract is incompatible or corrupt; rebuild with fresh local state")
        })?;
        deployment.module = module;
        if deployment.contract_version != chunk_contract::CONTRACT_VERSION {
            return Err(Error::Corrupt(
                "stored deployment contract version is unsupported; rebuild with fresh local state",
            ));
        }
        deployment.validate().map_err(Error::Corrupt)?;
        if declares_system_table(&deployment) {
            return Err(Error::Corrupt(
                "stored deployment declares a reserved chunk_ table; rebuild with fresh local state",
            ));
        }
        deployments.push(deployment);
    }
    Ok(deployments)
}

fn declares_system_table(deployment: &Deployment) -> bool {
    deployment.tables.keys().any(|table| crate::is_system_table(table))
}

pub(super) fn insert(transaction: &Connection, deployment: &Deployment) -> Result<()> {
    deployment.validate().map_err(Error::Invalid)?;
    if declares_system_table(deployment) {
        return Err(Error::Invalid("deployment declares a reserved chunk_ table"));
    }
    let encoded = serde_json::to_string(deployment)?;
    let retired: bool = transaction.query_row(
        "SELECT EXISTS(SELECT 1 FROM _chunk_retired_deployments WHERE id = ?1)",
        [&deployment.id],
        |row| row.get(0),
    )?;
    if retired {
        return Err(Error::Invalid("deployment identity was retired"));
    }
    let existing: Option<(String, Vec<u8>)> = transaction
        .query_row("SELECT contract, module FROM _chunk_deployments WHERE id = ?1", [&deployment.id], |row| {
            Ok((row.get(0)?, row.get(1)?))
        })
        .optional()?;
    if let Some((contract, module)) = existing {
        return if contract == encoded && module == deployment.module {
            Ok(())
        } else {
            Err(Error::Invalid("immutable deployment changed"))
        };
    }
    let count: i64 = transaction.query_row("SELECT count(*) FROM _chunk_deployments", [], |row| row.get(0))?;
    if count >= 16 {
        return Err(Error::Capacity);
    }
    transaction.execute(
        "INSERT INTO _chunk_deployments VALUES (?1, ?2, ?3)",
        params![deployment.id, encoded, deployment.module],
    )?;
    Ok(())
}

pub(super) fn retiring(connection: &Connection) -> Result<Vec<String>> {
    let mut statement = connection.prepare(
        "SELECT id FROM _chunk_deployments WHERE id IN (SELECT id FROM _chunk_retired_deployments) ORDER BY rowid",
    )?;
    Ok(statement.query_map([], |row| row.get(0))?.collect::<rusqlite::Result<_>>()?)
}

/// Records a retained deployment as retiring, which its release completes.
pub(super) fn retire(transaction: &Connection, id: &str) -> Result<()> {
    transaction.execute(
        "INSERT OR IGNORE INTO _chunk_retired_deployments SELECT id FROM _chunk_deployments WHERE id = ?1",
        [id],
    )?;
    Ok(())
}

pub(super) fn release(transaction: &Connection, id: &str) -> Result<bool> {
    let referenced: bool = transaction.query_row(
        "SELECT EXISTS(SELECT 1 FROM _chunk_jobs WHERE deployment=?1 AND state IN ('pending','running'))",
        [id],
        |row| row.get(0),
    )?;
    if referenced {
        return Err(Error::Invalid("deployment has unfinished jobs"));
    }
    let removed = transaction.execute("DELETE FROM _chunk_deployments WHERE id = ?1", [id])? != 0;
    if removed {
        transaction.execute("INSERT OR IGNORE INTO _chunk_retired_deployments VALUES (?1)", [id])?;
    }
    Ok(removed)
}

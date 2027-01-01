//! Groups messages into threads by their ids.
//!
//! Messages of one account that share an id in `Message-ID`, `In-Reply-To` or `References` are in
//! one thread, whatever their subjects say. That holds after every new message, so one message per
//! id is enough to find its thread. A thread's number is the row id of one of its messages.

use rusqlite::{OptionalExtension, Transaction, params};

/// Puts a new message into the thread of its ids, joining the threads that it links, and records
/// the ids.
pub(crate) fn assign(
    tx: &Transaction,
    account: i64,
    message: i64,
    ids: &[String],
) -> rusqlite::Result<()> {
    let mut threads = Vec::new();
    let mut find = tx.prepare_cached(
        "SELECT m.thread FROM message_ids i JOIN messages m ON m.id = i.message
         WHERE i.account = ?1 AND i.message_id = ?2 LIMIT 1",
    )?;
    for id in ids {
        let found = find.query_row(params![account, id], |r| r.get::<_, i64>(0));
        threads.extend(found.optional()?);
    }
    threads.sort_unstable();
    threads.dedup();
    // ponytail: the other threads move however large they are. Mail made to bridge threads one by
    // one costs quadratic time (10k messages: 12 s, 20k: 55 s, release build); real mail does
    // not. If it matters, move the smaller threads into the largest.
    let thread = threads.first().copied().unwrap_or(message);
    let mut join = tx.prepare_cached("UPDATE messages SET thread = ?1 WHERE thread = ?2")?;
    for other in threads.iter().skip(1) {
        join.execute(params![thread, other])?;
    }
    tx.execute(
        "UPDATE messages SET thread = ?1 WHERE id = ?2",
        params![thread, message],
    )?;
    let mut record = tx.prepare_cached(
        "INSERT OR IGNORE INTO message_ids (account, message_id, message) VALUES (?1, ?2, ?3)",
    )?;
    for id in ids {
        record.execute(params![account, id, message])?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeSet;

    use proptest::prelude::*;
    use rusqlite::Connection;

    use crate::store::{Header, MIGRATIONS, insert_message};

    /// An account, 1 or 2, and the ids of a message.
    type Mail = (i64, Vec<u8>);
    /// Which messages are together.
    type Grouping = BTreeSet<BTreeSet<usize>>;

    /// The threads after the messages arrived in this order.
    fn threads(mails: &[Mail], order: &[usize]) -> Grouping {
        let mut db = Connection::open_in_memory().unwrap();
        db.execute_batch(MIGRATIONS[0]).unwrap();
        db.execute_batch(
            "INSERT INTO accounts (id, address, host, port, user, security)
             VALUES (1, 'a@example.org', '', 1, '', ''), (2, 'b@example.org', '', 1, '', '')",
        )
        .unwrap();
        let tx = db.transaction().unwrap();
        for &n in order {
            let (account, ids) = &mails[n];
            let header = Header {
                message_ids: ids.iter().map(|id| format!("{id}@example.org")).collect(),
                ..Header::default()
            };
            insert_message(&tx, *account, &n.to_string(), &header).unwrap();
        }
        let mut query = tx.prepare("SELECT thread, sha256 FROM messages").unwrap();
        let mut groups = std::collections::BTreeMap::<i64, BTreeSet<usize>>::new();
        for row in query
            .query_map([], |r| {
                Ok((r.get::<_, i64>(0)?, r.get::<_, String>(1)?.parse().unwrap()))
            })
            .unwrap()
        {
            let (thread, n) = row.unwrap();
            groups.entry(thread).or_default().insert(n);
        }
        groups.into_values().collect()
    }

    /// What the threads must be: join groups until no two of one account share an id.
    fn expected(mails: &[Mail]) -> Grouping {
        let mut groups: Vec<(i64, BTreeSet<u8>, BTreeSet<usize>)> = Vec::new();
        for (n, (account, ids)) in mails.iter().enumerate() {
            let mut joined = (
                *account,
                ids.iter().copied().collect::<BTreeSet<_>>(),
                BTreeSet::from([n]),
            );
            groups.retain(|(other, ids, members)| {
                let linked = *other == joined.0 && !ids.is_disjoint(&joined.1);
                if linked {
                    joined.1.extend(ids);
                    joined.2.extend(members);
                }
                !linked
            });
            groups.push(joined);
        }
        groups.into_iter().map(|(_, _, members)| members).collect()
    }

    fn mails() -> impl Strategy<Value = (Vec<Mail>, Vec<usize>)> {
        let mail = (1..=2i64, prop::collection::vec(0..24u8, 0..4));
        prop::collection::vec(mail, 0..16).prop_flat_map(|mails| {
            let order: Vec<usize> = (0..mails.len()).collect();
            (Just(mails), Just(order).prop_shuffle())
        })
    }

    proptest! {
        #[test]
        fn arrival_order_does_not_change_the_threads((mails, order) in mails()) {
            prop_assert_eq!(threads(&mails, &order), expected(&mails));
        }
    }

    #[test]
    fn a_late_message_joins_two_threads() {
        let mails = [(1, vec![1]), (1, vec![2]), (2, vec![1, 2]), (1, vec![1, 2])];
        let apart = BTreeSet::from([0]);
        assert!(threads(&mails, &[0, 1, 2]).contains(&apart));
        assert_eq!(
            threads(&mails, &[0, 1, 2, 3]),
            Grouping::from([BTreeSet::from([0, 1, 3]), BTreeSet::from([2])])
        );
    }
}

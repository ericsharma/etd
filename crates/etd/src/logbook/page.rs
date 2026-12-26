//! The archive's lists (`LogSessions`, `LogOverview`, `LogSignals`) in
//! answers that a frame can hold: one page at a time (`LogPage`), or, for an
//! app that asks for all at once, the newest that fit.
use et_proto::MAX_FRAME;
use serde::Serialize;
use tracing::warn;

/// The most on one page.
const ITEMS: usize = 5000;
const BYTES: usize = 4 << 20;
/// The most in an answer with the whole list; the rest of the frame is for
/// what stands around it.
const WHOLE: usize = MAX_FRAME - (64 << 10);

/// Its bytes in an answer, with a comma: as JSON, which is longer than
/// postcard.
fn size(item: &impl Serialize) -> anyhow::Result<usize> {
    Ok(serde_json::to_string(item)?.len() + 1)
}

/// How many a page has when `limit` is asked for.
pub(super) fn most(limit: u32) -> usize {
    match limit {
        0 => ITEMS,
        n => (n as usize).min(ITEMS),
    }
}

/// The first page of `items`, and, if there are more, where the next one
/// starts: the `cursor` of its last item. At least one item, so that each
/// page goes on.
pub(super) fn first<T: Serialize>(
    items: impl IntoIterator<Item = T>,
    limit: u32,
    cursor: impl Fn(&T) -> String,
) -> anyhow::Result<(Vec<T>, Option<String>)> {
    let (mut page, mut bytes): (Vec<T>, usize) = (Vec::new(), 0);
    for item in items {
        bytes += size(&item)?;
        if page.len() == most(limit) || (bytes > BYTES && !page.is_empty()) {
            let next = page.last().map(&cursor);
            return Ok((page, next));
        }
        page.push(item);
    }
    Ok((page, None))
}

/// `items` in their order; if they do not fit in one answer, only the newest
/// of them (by `time`).
pub(super) fn newest<T: Serialize>(items: Vec<T>, what: &str, time: impl Fn(&T) -> u64) -> anyhow::Result<Vec<T>> {
    newest_within(items, what, time, WHOLE)
}

fn newest_within<T: Serialize>(items: Vec<T>, what: &str, time: impl Fn(&T) -> u64, most: usize) -> anyhow::Result<Vec<T>> {
    let sizes = items.iter().map(size).collect::<anyhow::Result<Vec<usize>>>()?;
    if sizes.iter().sum::<usize>() <= most {
        return Ok(items);
    }
    let mut order: Vec<usize> = (0..items.len()).collect();
    order.sort_by_key(|&i| std::cmp::Reverse(time(&items[i])));
    let mut kept = vec![false; items.len()];
    let mut bytes = 0;
    for i in order {
        bytes += sizes[i];
        if bytes > most {
            break;
        }
        kept[i] = true;
    }
    let all = items.len();
    let items: Vec<T> = items.into_iter().zip(kept).filter_map(|(item, kept)| kept.then_some(item)).collect();
    warn!("logbook: only the newest {} of {all} {what} fit in one answer; a newer app asks for them in pages", items.len());
    Ok(items)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn pages_go_on_to_the_end() {
        let all: Vec<u32> = (1..=5).collect();
        let (mut seen, mut after, mut pages) = (Vec::new(), 0, 0);
        loop {
            let rest = all.iter().copied().filter(|n| *n > after);
            let (page, next) = first(rest, 2, u32::to_string).unwrap();
            pages += 1;
            seen.extend(page);
            match next {
                Some(next) => after = next.parse().unwrap(),
                None => break,
            }
        }
        assert_eq!((seen, pages), (all, 3));
        assert_eq!(first(Vec::<u32>::new(), 2, u32::to_string).unwrap(), (vec![], None));
        assert_eq!(first([1, 2], 2, u32::to_string).unwrap(), (vec![1, 2], None), "just full: no empty page after it");
        assert_eq!((most(0), most(7), most(u32::MAX)), (ITEMS, 7, ITEMS));
    }

    #[test]
    fn a_page_is_under_its_size_but_never_empty() {
        let (one, many) = ("x".repeat(BYTES + 1), "y".repeat(BYTES / 3));
        let (page, next) = first([one.clone(), "b".into()], 0, |s| s[..1].to_string()).unwrap();
        assert_eq!((page, next.as_deref()), (vec![one], Some("x")));
        let (page, next) = first(vec![many; 5], 0, |_| "y".into()).unwrap();
        assert_eq!((page.len(), next.is_some()), (2, true));
    }

    #[test]
    fn what_does_not_fit_is_the_oldest() {
        let items = vec![(5, "a"), (9, "b"), (1, "c"), (7, "d")];
        let of = |most| newest_within(items.clone(), "things", |i| i.0, most).unwrap();
        // `[5,"a"]` and a comma: 8 bytes.
        assert_eq!(of(32), items);
        assert_eq!(of(31), [(5, "a"), (9, "b"), (7, "d")]);
        assert_eq!(of(17), [(9, "b"), (7, "d")]);
    }
}

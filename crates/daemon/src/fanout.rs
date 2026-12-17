//! 账号间并发。保留单账号内步骤顺序和旧接口的异常处理策略。
use crate::{api::ApiState, manager::Session, routine};
use anyhow::Result;
use std::{future::Future, sync::Arc, time::Duration};
use tokio::task::JoinSet;

#[derive(Clone, Copy)]
pub enum Collection {
    /// 按输入顺序返回。单个任务异常退出不丢掉其他账号的结果。
    Ordered,
    /// 礼包按完成顺序返回，任务异常时向上报错。
    Completion,
}

pub async fn collect<T, R, Fut>(
    targets: Vec<T>,
    mode: Collection,
    run: impl Fn(T) -> Fut,
) -> Result<Vec<R>>
where
    Fut: Future<Output = R> + Send + 'static,
    R: Send + 'static,
{
    let mut tasks = JoinSet::new();
    for (index, target) in targets.into_iter().enumerate() {
        let result = run(target);
        tasks.spawn(async move { (index, result.await) });
    }
    let mut rows = Vec::with_capacity(tasks.len());
    while let Some(joined) = tasks.join_next().await {
        match joined {
            Ok(row) => rows.push(row),
            Err(e) if matches!(mode, Collection::Ordered) => tracing::warn!("账号任务异常: {e}"),
            Err(e) => return Err(e.into()),
        }
    }
    if matches!(mode, Collection::Ordered) {
        rows.sort_unstable_by_key(|r| r.0);
    }
    Ok(rows.into_iter().map(|(_, row)| row).collect())
}

pub async fn fanout_accounts<R, Fut>(
    state: &Arc<ApiState>,
    ids: Option<&[String]>,
    mode: Collection,
    run: impl Fn(Arc<Session>) -> Fut,
) -> Result<Vec<R>>
where
    Fut: Future<Output = R> + Send + 'static,
    R: Send + 'static,
{
    collect(
        routine::ensure_target_sessions(state, ids).await?,
        mode,
        run,
    )
    .await
}

pub const MAX_STAGGER_SECS: u64 = 300;
pub async fn stagger(index: usize, seconds: u64, dry_run: bool) {
    if index > 0 && seconds > 0 && !dry_run {
        tokio::time::sleep(Duration::from_secs(seconds.min(MAX_STAGGER_SECS))).await;
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[tokio::test]
    async fn concurrent_results_keep_input_order_and_isolate_panics() {
        let barrier = Arc::new(tokio::sync::Barrier::new(3));
        let rows = collect(vec![3, 2, 1], Collection::Ordered, |n| {
            let b = barrier.clone();
            async move {
                b.wait().await;
                assert_ne!(n, 2);
                if n == 3 {
                    tokio::task::yield_now().await;
                }
                n
            }
        })
        .await
        .unwrap();
        assert_eq!(rows, [3, 1]);
        assert!(collect(vec![0], Collection::Completion, |n| async move {
            assert_ne!(n, 0)
        })
        .await
        .is_err());
    }
    #[tokio::test]
    async fn stagger_skips_first_and_preview() {
        tokio::time::timeout(Duration::from_secs(1), async {
            stagger(0, 300, false).await;
            stagger(1, 300, true).await;
        })
        .await
        .unwrap();
        assert!(
            tokio::time::timeout(Duration::from_millis(1), stagger(1, 1, false))
                .await
                .is_err()
        );
    }
}

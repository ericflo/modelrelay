use std::collections::HashSet;
use std::time::{Duration, Instant};

use modelrelay_server::prefix::{PrefixCheckpoint, RequestRoutingHints};
use modelrelay_server::routing::{
    CandidateWorker, ModelLoadedState, RouteReason, RoutingPolicy, RoutingState, RoutingStrategy,
    SpilloverMode,
};
use modelrelay_server::testing::ACCOUNT;
use proptest::prelude::*;

const TEST_MODEL: &str = "prop-test-model";

#[derive(Debug, Clone)]
struct GeneratedWorker {
    load: usize,
    max_concurrent: usize,
    context_window: Option<usize>,
    loaded_state: ModelLoadedState,
    penalized: bool,
    ewma_ttft_ms: Option<u64>,
    prefill_uncached_bytes: Option<usize>,
    prefill_ttft_ms: u64,
    warm_prefix_depth: usize,
    provider_idx: usize,
}

fn arb_strategy() -> impl Strategy<Value = RoutingStrategy> {
    prop_oneof![
        Just(RoutingStrategy::PrefixAware),
        Just(RoutingStrategy::PriorityFailover),
        Just(RoutingStrategy::LeastLoaded),
        Just(RoutingStrategy::RoundRobin),
    ]
}

fn arb_spillover() -> impl Strategy<Value = SpilloverMode> {
    prop_oneof![
        Just(SpilloverMode::SpillOnBusy),
        Just(SpilloverMode::CostBalanced),
        Just(SpilloverMode::StrictSticky),
    ]
}

fn arb_loaded_state() -> impl Strategy<Value = ModelLoadedState> {
    prop_oneof![
        Just(ModelLoadedState::Unloaded),
        Just(ModelLoadedState::Unknown),
        Just(ModelLoadedState::Loaded),
    ]
}

fn arb_context_window() -> impl Strategy<Value = Option<usize>> {
    prop_oneof![
        Just(None),
        Just(Some(4_096)),
        Just(Some(16_384)),
        Just(Some(65_536)),
        Just(Some(262_144)),
    ]
}

fn arb_worker() -> impl Strategy<Value = GeneratedWorker> {
    (
        1_usize..=8,
        0_usize..=7,
        arb_context_window(),
        arb_loaded_state(),
        any::<bool>(),
        proptest::option::of(10_u64..=5_000),
        proptest::option::of(1_024_usize..=65_536),
        10_u64..=2_000,
        0_usize..=4,
        0_usize..=2,
    )
        .prop_map(
            |(
                max_concurrent,
                raw_load,
                context_window,
                loaded_state,
                penalized,
                ewma_ttft_ms,
                prefill_uncached_bytes,
                prefill_ttft_ms,
                warm_prefix_depth,
                provider_idx,
            )| GeneratedWorker {
                // Eligible candidates always have `selection_load < max_concurrent`.
                load: raw_load % max_concurrent,
                max_concurrent,
                context_window,
                loaded_state,
                penalized,
                ewma_ttft_ms,
                prefill_uncached_bytes,
                prefill_ttft_ms,
                warm_prefix_depth,
                provider_idx,
            },
        )
}

fn sample_checkpoints() -> Vec<PrefixCheckpoint> {
    vec![
        PrefixCheckpoint {
            hash: 0x1111_0001,
            cumulative_bytes: 256,
        },
        PrefixCheckpoint {
            hash: 0x1111_0002,
            cumulative_bytes: 1_024,
        },
        PrefixCheckpoint {
            hash: 0x1111_0003,
            cumulative_bytes: 4_096,
        },
        PrefixCheckpoint {
            hash: 0x1111_0004,
            cumulative_bytes: 16_384,
        },
    ]
}

fn build_scenario(
    workers: &[GeneratedWorker],
    session_target: Option<usize>,
    now: Instant,
) -> (RoutingState, Vec<CandidateWorker>, RequestRoutingHints) {
    let mut state = RoutingState::default();
    let checkpoints = sample_checkpoints();
    let mut candidates = Vec::with_capacity(workers.len());

    for (idx, spec) in workers.iter().enumerate() {
        let worker_id = format!("w-{idx}");
        let worker_name = format!("gpu-{idx}");
        let provider = format!("p-{}", spec.provider_idx);

        if spec.warm_prefix_depth > 0 {
            let depth = spec.warm_prefix_depth.min(checkpoints.len());
            let slice = checkpoints[..depth].to_vec();
            let total_bytes = slice.last().map_or(0, |cp| cp.cumulative_bytes);
            let warm_hints = RequestRoutingHints {
                session_key: None,
                previous_response_id: None,
                prefix_checkpoints: slice,
                total_prompt_bytes: total_bytes,
            };
            state.record_dispatch(
                ACCOUNT,
                TEST_MODEL,
                &worker_id,
                &warm_hints,
                modelrelay_server::routing::RouteDecision {
                    worker_id: worker_id.clone(),
                    reason: RouteReason::ColdSpread,
                    matched_prefix_bytes: 0,
                    effective_matched_bytes: 0,
                },
                512,
                now,
            );
        }

        if let Some(ttft_ms) = spec.ewma_ttft_ms {
            state.record_ttft(&worker_id, TEST_MODEL, Duration::from_millis(ttft_ms));
        }
        if let Some(uncached) = spec.prefill_uncached_bytes {
            state.record_prefill_observation(
                &worker_id,
                TEST_MODEL,
                uncached,
                Duration::from_millis(spec.prefill_ttft_ms),
            );
        }
        if session_target == Some(idx) {
            let sess_hints = RequestRoutingHints {
                session_key: Some(0xABCD_EF01),
                previous_response_id: None,
                prefix_checkpoints: Vec::new(),
                total_prompt_bytes: 0,
            };
            state.record_dispatch(
                ACCOUNT,
                TEST_MODEL,
                &worker_id,
                &sess_hints,
                modelrelay_server::routing::RouteDecision {
                    worker_id: worker_id.clone(),
                    reason: RouteReason::ColdSpread,
                    matched_prefix_bytes: 0,
                    effective_matched_bytes: 0,
                },
                512,
                now,
            );
        }
        // Apply error penalty AFTER TTFT recording (since record_ttft clears errors).
        if spec.penalized {
            state.record_error(&worker_id, TEST_MODEL, now);
        }

        candidates.push(CandidateWorker {
            worker_id,
            worker_name,
            provider,
            worker_order_index: idx,
            selection_load: spec.load,
            max_concurrent: spec.max_concurrent,
            context_window: spec.context_window,
            loaded_state: spec.loaded_state,
        });
    }

    let request_hints = RequestRoutingHints {
        session_key: session_target.map(|_| 0xABCD_EF01),
        previous_response_id: None,
        prefix_checkpoints: checkpoints,
        total_prompt_bytes: 20_000,
    };

    (state, candidates, request_hints)
}

fn context_filtered<'a>(
    candidates: &'a [CandidateWorker],
    hints: &RequestRoutingHints,
    policy: &RoutingPolicy,
) -> Vec<&'a CandidateWorker> {
    if policy.respect_context_window && hints.estimated_prompt_tokens() > 0 {
        let needed = hints.estimated_prompt_tokens();
        let fitting: Vec<&CandidateWorker> = candidates
            .iter()
            .filter(|c| {
                c.context_window
                    .is_none_or(|ctx| (needed as u128) * 100 <= (ctx as u128) * 95)
            })
            .collect();
        if !fitting.is_empty() {
            return fitting;
        }
    }
    candidates.iter().collect()
}

proptest! {
    #![proptest_config(ProptestConfig::with_cases(512))]

    /// Universal health, membership, and context-window safety invariants across
    /// every strategy and spillover mode.
    #[test]
    fn prop_universal_health_membership_and_context_invariants(
        workers in prop::collection::vec(arb_worker(), 1..=6),
        strategy in arb_strategy(),
        spillover_mode in arb_spillover(),
        respect_context_window in any::<bool>(),
        prefer_loaded_models in any::<bool>(),
        sticky_after_overflow in any::<bool>(),
        prompt_bytes in 0_usize..=120_000,
        session_idx in proptest::option::of(0_usize..6),
        priority_perm in prop::collection::vec(0_usize..6, 0..=4),
        rr_offset in 0_usize..16,
    ) {
        let now = Instant::now();
        let session_target = session_idx.filter(|&i| i < workers.len());
        let (mut state, candidates, mut hints) = build_scenario(&workers, session_target, now);
        hints.total_prompt_bytes = prompt_bytes;

        let worker_priority: Vec<String> = priority_perm
            .into_iter()
            .filter(|&i| i < workers.len())
            .map(|i| format!("gpu-{i}"))
            .collect();

        let policy = RoutingPolicy {
            strategy,
            spillover_mode,
            min_prefix_bytes: 512,
            prefix_ttl: Duration::from_mins(15),
            prefix_aware_queue: true,
            respect_context_window,
            prefer_loaded_models,
            allow_client_overrides: true,
            worker_priority,
            sticky_after_overflow,
        };

        let expected_pool = context_filtered(&candidates, &hints, &policy);
        let expected_ids: HashSet<&str> = expected_pool
            .iter()
            .map(|c| c.worker_id.as_str())
            .collect();
        let has_healthy_in_pool = expected_pool
            .iter()
            .any(|c| !state.is_worker_penalized(&c.worker_id, TEST_MODEL, now));

        let decision = state
            .select_worker(
                ACCOUNT,
                TEST_MODEL,
                &candidates,
                &hints,
                &policy,
                now,
                |slice| Some(slice[rr_offset % slice.len()].worker_id.clone()),
            )
            .expect("non-empty candidate list must yield a decision");

        // 1. Returned worker is always a member of the context-eligible candidate pool.
        prop_assert!(
            expected_ids.contains(decision.worker_id.as_str()),
            "chosen worker {} was outside context-eligible pool {:?}",
            decision.worker_id,
            expected_ids
        );

        // 2. Universal health invariant: never pick a penalized worker when any
        //    healthy candidate exists in the eligible pool.
        if has_healthy_in_pool {
            prop_assert!(
                !state.is_worker_penalized(&decision.worker_id, TEST_MODEL, now),
                "strategy {:?}/{:?} selected penalized worker {} despite healthy peer in pool",
                strategy,
                spillover_mode,
                decision.worker_id
            );
        }
    }

    /// PrefixAware invariant: a unique healthy idle worker with a warm prefix
    /// (`effective_matched_bytes >= min_prefix_bytes`) always wins with `PrefixHit`.
    #[test]
    fn prop_prefix_aware_unique_healthy_idle_warm_always_sticks(
        mut workers in prop::collection::vec(arb_worker(), 2..=6),
        warm_idx_raw in 0_usize..6,
        spillover_mode in arb_spillover(),
        prefer_loaded_models in any::<bool>(),
    ) {
        let now = Instant::now();
        let warm_idx = warm_idx_raw % workers.len();

        // Make `warm_idx` the unique healthy idle worker with a warm prefix (>= 1024 B).
        for (idx, w) in workers.iter_mut().enumerate() {
            w.context_window = None;
            if idx == warm_idx {
                w.load = 0;
                w.penalized = false;
                w.warm_prefix_depth = 3; // 4096 bytes >= 512
            } else {
                w.warm_prefix_depth = 0;
            }
        }

        let (mut state, candidates, hints) = build_scenario(&workers, None, now);
        let policy = RoutingPolicy {
            strategy: RoutingStrategy::PrefixAware,
            spillover_mode,
            prefer_loaded_models,
            ..RoutingPolicy::default()
        };

        let decision = state
            .select_worker(ACCOUNT, TEST_MODEL, &candidates, &hints, &policy, now, |s| {
                Some(s[0].worker_id.clone())
            })
            .expect("decision expected");

        prop_assert_eq!(decision.worker_id, format!("w-{warm_idx}"));
        prop_assert_eq!(decision.reason, RouteReason::PrefixHit);
    }

    /// Divergent shared-prefix invariant: when an idle healthy worker holds a
    /// deeper branch `[shared_trunk, branch_a]` and at least one other healthy
    /// idle worker is completely cold, an incoming request `[shared_trunk, branch_b]`
    /// under `PrefixAware` must cold-spread to a cold idle peer instead of
    /// sticking to the worker holding `branch_a`.
    #[test]
    fn prop_prefix_aware_divergent_shared_trunk_spreads_to_cold_idle_peer(
        mut workers in prop::collection::vec(arb_worker(), 2..=6),
        warm_idx_raw in 0_usize..6,
        cold_idx_raw in 0_usize..6,
        trunk_bytes in 512_usize..=16_384,
        tail_bytes in 64_usize..=32_768,
        spillover_mode in arb_spillover(),
    ) {
        let now = Instant::now();
        let n = workers.len();
        let warm_idx = warm_idx_raw % n;
        let cold_idx = if cold_idx_raw % n == warm_idx {
            (warm_idx + 1) % n
        } else {
            cold_idx_raw % n
        };

        let mut state = RoutingState::default();
        let mut candidates = Vec::with_capacity(n);

        let warm_branch = RequestRoutingHints {
            session_key: None,
            previous_response_id: None,
            prefix_checkpoints: vec![
                PrefixCheckpoint {
                    hash: 0xAAAA_0001,
                    cumulative_bytes: trunk_bytes,
                },
                PrefixCheckpoint {
                    hash: 0xBBBB_0001,
                    cumulative_bytes: trunk_bytes + tail_bytes,
                },
            ],
            total_prompt_bytes: trunk_bytes + tail_bytes,
        };

        for (idx, spec) in workers.iter_mut().enumerate() {
            let worker_id = format!("w-{idx}");
            spec.context_window = None;
            spec.loaded_state = ModelLoadedState::Unknown;
            if idx == warm_idx {
                spec.load = 0;
                spec.penalized = false;
                state.record_dispatch(
                    ACCOUNT,
                    TEST_MODEL,
                    &worker_id,
                    &warm_branch,
                    modelrelay_server::routing::RouteDecision {
                        worker_id: worker_id.clone(),
                        reason: RouteReason::ColdSpread,
                        matched_prefix_bytes: 0,
                        effective_matched_bytes: 0,
                    },
                    512,
                    now,
                );
            } else if idx == cold_idx {
                spec.load = 0;
                spec.penalized = false;
            } else {
                spec.load = 0;
                spec.penalized = false;
                state.record_dispatch(
                    ACCOUNT,
                    TEST_MODEL,
                    &worker_id,
                    &warm_branch,
                    modelrelay_server::routing::RouteDecision {
                        worker_id: worker_id.clone(),
                        reason: RouteReason::ColdSpread,
                        matched_prefix_bytes: 0,
                        effective_matched_bytes: 0,
                    },
                    512,
                    now,
                );
            }

            candidates.push(CandidateWorker {
                worker_id,
                worker_name: format!("gpu-{idx}"),
                provider: format!("p-{}", spec.provider_idx),
                worker_order_index: idx,
                selection_load: spec.load,
                max_concurrent: spec.max_concurrent,
                context_window: None,
                loaded_state: ModelLoadedState::Unknown,
            });
        }

        let incoming_divergent = RequestRoutingHints {
            session_key: None,
            previous_response_id: None,
            prefix_checkpoints: vec![
                PrefixCheckpoint {
                    hash: 0xAAAA_0001,
                    cumulative_bytes: trunk_bytes,
                },
                PrefixCheckpoint {
                    hash: 0xCCCC_0002,
                    cumulative_bytes: trunk_bytes + tail_bytes,
                },
            ],
            total_prompt_bytes: trunk_bytes + tail_bytes,
        };

        let policy = RoutingPolicy {
            strategy: RoutingStrategy::PrefixAware,
            spillover_mode,
            ..RoutingPolicy::default()
        };

        let decision = state
            .select_worker(
                ACCOUNT,
                TEST_MODEL,
                &candidates,
                &incoming_divergent,
                &policy,
                now,
                |s| Some(s[0].worker_id.clone()),
            )
            .expect("decision expected");

        prop_assert_eq!(decision.worker_id, format!("w-{cold_idx}"));
        prop_assert_eq!(decision.reason, RouteReason::ColdSpread);
    }

    /// SpillOnBusy invariant: when the warm healthy worker is busy and at least one
    /// healthy idle peer exists (without its own warm prefix/session), SpillOnBusy
    /// always spills concurrently to a healthy idle peer.
    #[test]
    fn prop_spill_on_busy_always_spills_to_healthy_idle(
        mut workers in prop::collection::vec(arb_worker(), 2..=6),
        warm_idx_raw in 0_usize..6,
        idle_idx_raw in 0_usize..6,
    ) {
        let now = Instant::now();
        let n = workers.len();
        let warm_idx = warm_idx_raw % n;
        let idle_idx = if idle_idx_raw % n == warm_idx {
            (warm_idx + 1) % n
        } else {
            idle_idx_raw % n
        };

        for (idx, w) in workers.iter_mut().enumerate() {
            w.context_window = None;
            if idx == warm_idx {
                w.max_concurrent = w.max_concurrent.max(2);
                w.load = 1; // busy with free capacity
                w.penalized = false;
                w.warm_prefix_depth = 3;
            } else if idx == idle_idx {
                w.load = 0;
                w.penalized = false;
                w.warm_prefix_depth = 0;
            } else {
                w.warm_prefix_depth = 0;
            }
        }

        let (mut state, candidates, hints) = build_scenario(&workers, None, now);
        let policy = RoutingPolicy {
            strategy: RoutingStrategy::PrefixAware,
            spillover_mode: SpilloverMode::SpillOnBusy,
            ..RoutingPolicy::default()
        };

        let decision = state
            .select_worker(ACCOUNT, TEST_MODEL, &candidates, &hints, &policy, now, |s| {
                Some(s[0].worker_id.clone())
            })
            .expect("decision expected");

        let chosen = candidates
            .iter()
            .find(|c| c.worker_id == decision.worker_id)
            .expect("chosen candidate must exist");
        prop_assert_eq!(decision.reason, RouteReason::ConcurrentSpillover);
        prop_assert_eq!(chosen.selection_load, 0);
        prop_assert!(!state.is_worker_penalized(&chosen.worker_id, TEST_MODEL, now));
    }

    /// StrictSticky invariant: when a healthy busy worker is uniquely warm and no
    /// healthy idle peer is warm or session-pinned, StrictSticky sticks to it.
    #[test]
    fn prop_strict_sticky_sticks_to_warm_busy_over_idle(
        mut workers in prop::collection::vec(arb_worker(), 2..=6),
        warm_idx_raw in 0_usize..6,
    ) {
        let now = Instant::now();
        let warm_idx = warm_idx_raw % workers.len();

        for (idx, w) in workers.iter_mut().enumerate() {
            w.context_window = None;
            if idx == warm_idx {
                w.max_concurrent = w.max_concurrent.max(2);
                w.load = 1;
                w.penalized = false;
                w.warm_prefix_depth = 3;
            } else {
                w.load = 0;
                w.penalized = false;
                w.warm_prefix_depth = 0;
            }
        }

        let (mut state, candidates, hints) = build_scenario(&workers, None, now);
        let policy = RoutingPolicy {
            strategy: RoutingStrategy::PrefixAware,
            spillover_mode: SpilloverMode::StrictSticky,
            ..RoutingPolicy::default()
        };

        let decision = state
            .select_worker(ACCOUNT, TEST_MODEL, &candidates, &hints, &policy, now, |s| {
                Some(s[0].worker_id.clone())
            })
            .expect("decision expected");

        prop_assert_eq!(decision.worker_id, format!("w-{warm_idx}"));
        prop_assert_eq!(decision.reason, RouteReason::WarmBusySticky);
    }

    /// LeastLoaded invariant: always selects a candidate achieving the minimum
    /// normalized load ratio among healthy candidates (or all if all are penalized).
    #[test]
    fn prop_least_loaded_minimizes_load_ratio_among_healthy(
        mut workers in prop::collection::vec(arb_worker(), 2..=6),
        prefer_loaded_models in any::<bool>(),
    ) {
        let now = Instant::now();
        for w in &mut workers {
            w.context_window = None;
        }
        let (mut state, candidates, hints) = build_scenario(&workers, None, now);
        let policy = RoutingPolicy {
            strategy: RoutingStrategy::LeastLoaded,
            prefer_loaded_models,
            ..RoutingPolicy::default()
        };

        let decision = state
            .select_worker(ACCOUNT, TEST_MODEL, &candidates, &hints, &policy, now, |s| {
                Some(s[0].worker_id.clone())
            })
            .expect("decision expected");

        let healthy: Vec<&CandidateWorker> = candidates
            .iter()
            .filter(|c| !state.is_worker_penalized(&c.worker_id, TEST_MODEL, now))
            .collect();
        let pool: Vec<&CandidateWorker> = if healthy.is_empty() {
            candidates.iter().collect()
        } else {
            healthy
        };
        let chosen = candidates
            .iter()
            .find(|c| c.worker_id == decision.worker_id)
            .expect("chosen must exist");
        let chosen_num = chosen.selection_load as u128;
        let chosen_den = chosen.max_concurrent.max(1) as u128;

        for other in &pool {
            let other_num = other.selection_load as u128;
            let other_den = other.max_concurrent.max(1) as u128;
            prop_assert!(
                chosen_num * other_den <= other_num * chosen_den,
                "chosen {}/{} exceeded candidate {}/{}",
                chosen.selection_load,
                chosen.max_concurrent,
                other.selection_load,
                other.max_concurrent
            );
        }
    }

    /// Tenant isolation invariant: prefix trie entries, session affinity, and
    /// Responses-API affinity recorded for tenant A never leak to tenant B.
    #[test]
    fn prop_tenant_isolation_for_prefixes_and_affinity(
        hashes in prop::collection::vec(any::<u64>(), 1..=6),
        session_key in any::<u64>(),
        response_suffix in "[a-z0-9]{1,12}",
        owner_a_idx in 0_usize..3,
        owner_b_idx in 0_usize..3,
    ) {
        prop_assume!(owner_a_idx != owner_b_idx);
        // `relay` is an account name like any other.
        let owners = ["relay", "tenant-alpha", "tenant-beta"];
        let owner_a = owners[owner_a_idx];
        let owner_b = owners[owner_b_idx];

        let now = Instant::now();
        let ttl = Duration::from_mins(15);
        let mut state = RoutingState::default();

        let checkpoints: Vec<PrefixCheckpoint> = hashes
            .into_iter()
            .enumerate()
            .map(|(i, hash)| PrefixCheckpoint {
                hash,
                cumulative_bytes: (i + 1) * 512,
            })
            .collect();
        let total_prompt_bytes = checkpoints.last().map_or(0, |cp| cp.cumulative_bytes);
        let response_id = format!("resp_{response_suffix}");
        let hints = RequestRoutingHints {
            session_key: Some(session_key),
            previous_response_id: Some(response_id.clone()),
            prefix_checkpoints: checkpoints.clone(),
            total_prompt_bytes,
        };

        state.record_dispatch(
            owner_a,
            TEST_MODEL,
            "w-0",
            &hints,
            modelrelay_server::routing::RouteDecision {
                worker_id: "w-0".to_string(),
                reason: RouteReason::ColdSpread,
                matched_prefix_bytes: 0,
                effective_matched_bytes: 0,
            },
            512,
            now,
        );
        state.record_response_affinity(owner_a, response_id, "w-0", now);

        let candidate = CandidateWorker {
            worker_id: "w-0".to_string(),
            worker_name: "gpu-0".to_string(),
            provider: "p-0".to_string(),
            worker_order_index: 0,
            selection_load: 0,
            max_concurrent: 2,
            context_window: None,
            loaded_state: ModelLoadedState::Loaded,
        };

        // Owner A sees its own prefix and affinity.
        prop_assert!(
            state
                .match_prefix_for_candidates(
                    owner_a,
                    TEST_MODEL,
                    &checkpoints,
                    std::slice::from_ref(&candidate),
                    now,
                    ttl
                )
                .contains_key("w-0")
        );
        prop_assert_eq!(
            state.lookup_explicit_affinity(owner_a, TEST_MODEL, &hints, now, ttl),
            Some("w-0")
        );

        // Owner B sees NOTHING from Owner A.
        prop_assert!(
            state
                .match_prefix_for_candidates(owner_b, TEST_MODEL, &checkpoints, &[candidate], now, ttl)
                .is_empty()
        );
        prop_assert_eq!(
            state.match_prefix_for_single_worker(owner_b, TEST_MODEL, &hints, "w-0", 2, now, ttl),
            0
        );
        prop_assert_eq!(
            state.lookup_explicit_affinity(owner_b, TEST_MODEL, &hints, now, ttl),
            None
        );
    }

    /// Extreme prompt & context window values never panic or overflow.
    #[test]
    fn prop_context_window_guard_never_overflows(
        prompt_bytes in prop_oneof![
            0_usize..=100_000,
            Just(usize::MAX / 100),
            Just(usize::MAX / 4),
            Just(usize::MAX),
        ],
        ctx_a in prop_oneof![
            Just(None),
            Just(Some(0)),
            Just(Some(1)),
            Just(Some(32_768)),
            Just(Some(usize::MAX / 95)),
            Just(Some(usize::MAX)),
        ],
        ctx_b in prop_oneof![
            Just(None),
            Just(Some(0)),
            Just(Some(1)),
            Just(Some(131_072)),
            Just(Some(usize::MAX)),
        ],
    ) {
        let now = Instant::now();
        let mut state = RoutingState::default();
        let candidates = vec![
            CandidateWorker {
                worker_id: "w-a".to_string(),
                worker_name: "gpu-a".to_string(),
                provider: "p".to_string(),
                worker_order_index: 0,
                selection_load: 0,
                max_concurrent: 1,
                context_window: ctx_a,
                loaded_state: ModelLoadedState::Unknown,
            },
            CandidateWorker {
                worker_id: "w-b".to_string(),
                worker_name: "gpu-b".to_string(),
                provider: "p".to_string(),
                worker_order_index: 1,
                selection_load: 0,
                max_concurrent: 1,
                context_window: ctx_b,
                loaded_state: ModelLoadedState::Unknown,
            },
        ];
        let hints = RequestRoutingHints {
            total_prompt_bytes: prompt_bytes,
            ..RequestRoutingHints::default()
        };
        let decision = state.select_worker(
            ACCOUNT,
            TEST_MODEL,
            &candidates,
            &hints,
            &RoutingPolicy::default(),
            now,
            |s| Some(s[0].worker_id.clone()),
        );
        prop_assert!(decision.is_some());
    }

    /// Disconnect + sweep invariants: disconnecting a worker immediately invalidates
    /// all of its prefix & affinity matches, and sweeping after TTL leaves 0 nodes.
    #[test]
    fn prop_disconnect_and_ttl_sweep_cleanup(
        hashes in prop::collection::vec(any::<u64>(), 1..=8),
        session_key in any::<u64>(),
        do_disconnect in any::<bool>(),
    ) {
        let now = Instant::now();
        let ttl = Duration::from_secs(60);
        let mut state = RoutingState::default();
        let checkpoints: Vec<PrefixCheckpoint> = hashes
            .into_iter()
            .enumerate()
            .map(|(i, hash)| PrefixCheckpoint {
                hash,
                cumulative_bytes: (i + 1) * 512,
            })
            .collect();
        let hints = RequestRoutingHints {
            session_key: Some(session_key),
            previous_response_id: Some("resp_cleanup".to_string()),
            prefix_checkpoints: checkpoints.clone(),
            total_prompt_bytes: checkpoints.last().map_or(0, |c| c.cumulative_bytes),
        };
        state.record_dispatch(
            ACCOUNT,
            TEST_MODEL,
            "w-0",
            &hints,
            modelrelay_server::routing::RouteDecision {
                worker_id: "w-0".to_string(),
                reason: RouteReason::ColdSpread,
                matched_prefix_bytes: 0,
                effective_matched_bytes: 0,
            },
            512,
            now,
        );
        state.record_response_affinity(ACCOUNT, "resp_cleanup".to_string(), "w-0", now);

        let candidate = CandidateWorker {
            worker_id: "w-0".to_string(),
            worker_name: "gpu-0".to_string(),
            provider: "p".to_string(),
            worker_order_index: 0,
            selection_load: 0,
            max_concurrent: 1,
            context_window: None,
            loaded_state: ModelLoadedState::Unknown,
        };

        if do_disconnect {
            state.on_worker_disconnected("w-0");
            prop_assert!(
                state
                    .match_prefix_for_candidates(
                        ACCOUNT,
                        TEST_MODEL,
                        &checkpoints,
                        std::slice::from_ref(&candidate),
                        now,
                        ttl
                    )
                    .is_empty()
            );
            prop_assert_eq!(state.worker_warm_prefix_count("w-0", ACCOUNT), 0);
            prop_assert_eq!(
                state.lookup_explicit_affinity(ACCOUNT, TEST_MODEL, &hints, now, ttl),
                None
            );
            state.sweep_expired(now, ttl);
            prop_assert_eq!(state.telemetry_snapshot(ACCOUNT).tracked_prefix_nodes, 0);
        } else {
            let expired = now + ttl + Duration::from_secs(1);
            state.sweep_expired(expired, ttl);
            prop_assert_eq!(state.telemetry_snapshot(ACCOUNT).tracked_prefix_nodes, 0);
            prop_assert!(
                state
                    .match_prefix_for_candidates(ACCOUNT, TEST_MODEL, &checkpoints, &[candidate], expired, ttl)
                    .is_empty()
            );
            prop_assert_eq!(
                state.lookup_explicit_affinity(ACCOUNT, TEST_MODEL, &hints, expired, ttl),
                None
            );
        }
    }
}

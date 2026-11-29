//! Integration tests of `hya/multi-agent` in the real app composition, built
//! as one binary. Each test composes the bare kernel plus this bundle,
//! `hya/agent-channels`, `hya/hashline`, `hya/core-agents`, and any bundle it
//! exercises (`support::settings`); the native ones are dev-dependencies, so
//! `cargo test -p hya-multi-agent` builds their cdylibs in the same
//! invocation.
//!
//! # Core tests CHR-43 deleted, and where each one went
//!
//! `->` names the test that now holds the assertions (a bare name is in this
//! binary; `core::` is `hya-multi-agent-core`, `channels::` is
//! `hya-agent-channels-core`, `engine::`/`app::`/`server::` the core crates).
//! `gone:` marks a test of a core mechanism that no longer exists, with why.
//!
//! `hya-engine/tests/it/report_and_wait.rs`
//! - accepted_report_ends_turn_after_batch_rejects_duplicate_and_revives -> accepted_report_ends_the_turn_refuses_a_duplicate_archives_and_revives
//! - archive_idle_member_actionable_errors_and_user_steer_lifecycle -> core::archive_cancels_the_member_and_records_the_parent_archive, server_members::archive_and_steer_refuse_non_members_alike_over_http_and_grpc
//! - channel_policy_captured_snapshot_stays_pinned_across_catalog_refresh -> channel_gaps::a_members_channel_policy_holds_until_its_next_turn_is_admitted
//! - channel_policy_defaults_bundle_restrictions_and_trust_isolation -> channels::send_enforces_policy_user_stop_claim_and_revival (bundle restrictions); channels::channel_gaps::installed_channel_declarations_only_narrow_the_trusted_defaults
//! - channel_policy_denials_for_steer_report_public_send_and_unit_mail -> channels::send_enforces_policy_user_stop_claim_and_revival, channels::channel_read_tool_uri_parser_and_policy_helpers
//! - channel_read_history_normalization_handle_dm_and_heartbeats_status -> channels::send_list_and_channel_uri_handler_round_trip, channels::send_routes_each_address_form_and_list_channel_renders_team_heartbeats
//! - empty_or_length_cut_final_answer_leaves_member_idle_unreported -> empty_or_length_cut_final_answer_leaves_the_member_idle_unreported
//! - final_answer_delivers_report_and_revives_while_unread_mail_blocks_until_handled -> final_answer_is_the_report_and_unread_mail_defers_it
//! - forced_stop_handoff_carries_prior_facts_and_is_searchable -> core::terminal_handoff_supports_model_and_deterministic_degraded_fallback, core::search_archived_lists_own_archived_direct_children_by_query
//! - handoff_policy_deterministic_skips_summarizer_while_default_invokes_it -> core::the_agents_handoff_policy_decides_whether_a_model_writes_the_handoff
//! - refused_report_is_dropped_until_member_reports_again -> report_with_unread_mail_is_refused_with_the_ways_to_read_it, report_with_a_live_child_is_refused
//! - report_archives_end_to_end_mints_channels_and_revives_via_handle_and_dm -> accepted_report_ends_the_turn_refuses_a_duplicate_archives_and_revives, contract::send_to_an_archived_member_revives_it_through_the_supervisor
//! - report_gate_rejects_unread_mail_live_children_and_accepts_current_wake_mail -> report_with_unread_mail_is_refused_with_the_ways_to_read_it, report_with_a_live_child_is_refused
//! - resident_member_row_lifecycle_cancel_failed_turn_and_failed_shutdown_rollback -> turn_end::archiving_a_busy_member_cancels_its_turn_with_cause_archived, core::the_service_stop_ends_members_with_the_drain_cause, supervisor_gaps::a_refused_shutdown_archive_leaves_the_member_live, supervisor_gaps::a_failed_member_turn_reports_failure_to_its_parent
//! - revive_rejects_non_parent_and_claim_conflict_leaves_child_unchanged -> members_api::concurrent_mail_revives_an_archived_member_once, supervisor_gaps::a_send_from_a_non_parent_is_refused_without_reviving_or_writing
//! - root_teardown_and_delete_session_cancel_busy_and_archive_descendants -> server_members::deleting_a_member_is_refused_and_deleting_the_root_ends_the_team, core::root_deletion_is_refused_at_the_drain_deadline_when_a_turn_never_ends
//! - steer_notice_multibyte_channel_id_harness_notice_and_bus_lag_resync -> channels::steer_hook_stages_ack_and_notifies_after_commit, contract::user_stop_holds_the_member_and_publishes_it_as_user_stopped, channels::channel_gaps::steer_notices_cut_multibyte_mail_and_name_the_channel_but_not_for_harness_notices, core::channel_gap_tests::bus_lag_resync_on_capacity_four_bus_with_32_heartbeats_recovers_body_and_cursor
//! - steer_tool_result_injection_non_object_shapes_and_transactional_rollback -> engine::steer_notices_on_one_result_accumulate, engine::staged_extension_events_commit_with_the_tool_result_and_run_callbacks_after_commit
//! - wait_distinguishes_stalled_user_stopped_nothing_to_wait_for_and_unknown_target -> wait_reports_a_member_that_stopped_without_a_result_as_stalled, wait_returns_the_report_then_already_finished_and_refuses_unknown_targets, core::wait_result_flags_already_finished_stalled_and_read_mail
//! - wait_finishes_on_final_answer_and_defers_until_live_subagent_reports -> final_answer_is_the_report_and_unread_mail_defers_it, core::wait_returns_the_report_of_a_member_finishing_during_the_call
//! - wait_mail_dedup_cursor_and_direct_mail_survives_twenty_reports -> core::crowded_direct_mail_requires_another_page, core::fifteen_reports_keep_every_member_row
//! - wait_mail_wake_channels_off_harness_mail_and_snapshot_timeout_zero -> core::wait_schema_description_depends_on_the_mail_wake, core::wait_spec_defaults_clamps_and_names_bad_fields, supervisor_gaps::a_zero_timeout_wait_returns_the_current_mail_snapshot
//! - wait_returns_on_member_report_any_mode_and_budget_kill -> core::wait_returns_the_report_of_a_member_finishing_during_the_call, governor::the_message_budget_ends_the_team_and_archives_its_members
//! - wait_times_out_and_aborts_promptly_on_cancellation -> core::wait_times_out_on_a_working_member_and_aborts_promptly_on_cancellation
//! - wait_tracks_woken_after_report_and_already_finished_targets -> wait_returns_the_report_then_already_finished_and_refuses_unknown_targets
//! - wait_transactional_commit_mask_retry_nested_pages_and_paging_steering -> engine::a_partial_page_or_a_turn_ending_call_withholds_notices_until_the_round_ends, engine::a_replaced_withholding_result_drops_its_staged_events_and_the_rounds_notices, core::a_partial_mail_page_withholds_notices_for_the_round, core::a_wait_ack_follows_its_call_under_any_name_and_an_error_drops_it, core::crowded_nested_reports_preserve_direct_harness_mail_through_host_spilling
//!
//! `hya-engine/tests/it/subagent_lifecycle.rs`
//! - actor_stream_deltas_execute_no_sql -> resident_lifecycle::actor_stream_deltas_execute_no_sql
//! - explicit_idle_and_running_resident_stop_fences_drops_mail_and_revives -> turn_end::user_stop_holds_members_until_the_user_acts, contract::user_stop_holds_the_member_and_publishes_it_as_user_stopped
//! - governor_enforces_stream_partitions_concurrency_and_max_depth -> core::stream_permits_come_from_the_class_of_the_depth_and_return_on_drop, core::governor_enforces_clamped_concurrency_and_fixed_depth, governor::member_streams_are_capped_by_max_concurrency
//! - handle_naming_never_reuses_archived_leaf_and_preserves_legacy_counter_handles -> task_tool::handles_are_unique_nested_and_never_reuse_an_archived_leaf
//! - handle_naming_prefix_sanitization_nesting_and_seeded_reproducibility -> core::sanitized_prefixes_are_always_valid, core::handle_namer_mints_unique_leaves_and_releases_reservations
//! - message_budget_kill_terminates_sidecar_and_removes_resident_slot -> governor::the_message_budget_ends_the_team_and_archives_its_members
//! - narrow_bundle_member_gets_coordination_tools_reads_dm_and_reports -> engine::reads_only_registered_schemes_and_lists_their_descriptions (view flags); channel_gaps::a_narrow_bundle_member_reads_its_dm_and_reports
//! - observability_isolation_and_verbatim_spawn_directive -> core::a_spawned_member_runs_its_directive_and_reports_its_final_answer
//! - resident_initial_task_survives_claim_takeover_and_parent_dm_policy -> core::restart_recovery_fences_aborts_and_starts_episodes_after_restore
//! - resident_message_budget_kill_cancels_team_and_archives_members -> governor::the_message_budget_ends_the_team_and_archives_its_members
//! - resident_nested_spawn_completes_and_run_residents_rejects_failed_child -> nested_spawn_tree::nested_spawn_reaches_root_tree_and_registers_two_generations_in_roster, supervisor_gaps::a_failed_member_turn_reports_failure_to_its_parent
//! - resident_prework_sidecar_loss_preserves_pending_mail_and_revives -> resident_lifecycle::sidecar_failed_episode_revives_with_new_mail_and_preserved_tools
//! - resident_registration_failure_claim_fencing_and_pre_stop_mail_persistence -> spawn_admission::root_registration_failure_leaves_zero_side_effects, spawn_admission::mid_batch_mail_failure_rolls_back_every_member_and_the_main_registration
//! - resident_replacement_declaration_drift_disables_once_and_revives -> sidecar::a_replacement_sidecar_that_drifts_fails_the_member_once_and_mail_revives_it
//! - resident_sidecar_hook_transport_loss_all_stages -> resident_lifecycle::running_sidecar_loss_removes_episode_before_archive_publication, resident_lifecycle::idle_sidecar_loss_drops_handle_and_next_wake_starts_fresh; sidecar::sidecar_loss_inside_each_hook_fails_the_member_and_mail_revives_it
//! - resident_sidecar_ready_failure_and_idle_loss_reap -> resident_lifecycle::sidecar_start_failure_reports_failure_to_parent, resident_lifecycle::idle_sidecar_loss_drops_handle_and_next_wake_starts_fresh
//! - resident_wakes_for_one_turn_quiescence_synthesizes_and_report_notice_owes_wake -> core::a_team_formed_inside_the_leads_turn_waits_for_that_turn, supervisor_gaps::a_report_during_the_leads_turn_wakes_the_lead_after_it
//! - running_resident_sidecar_loss_aborts_and_handles_terminate_failure -> resident_lifecycle::running_sidecar_loss_removes_episode_before_archive_publication, resident_lifecycle::sidecar_loss_flushes_stream_and_reports_failure_to_parent
//! - running_resident_sidecar_loss_never_takes_over_claim_or_runs_recovery_tx -> resident_lifecycle::running_sidecar_loss_removes_episode_before_archive_publication
//! - sidecar_ack_precedes_running_state_for_initial_and_mailbox_wakes -> resident_lifecycle::sidecar_ack_precedes_running_state_for_initial_and_mailbox_wakes
//! - sidecar_hooks_mutate_tool_isolate_child_events_and_compose_with_plugin_hooks -> sidecar::sidecar_hooks_rewrite_the_tool_see_only_their_session_and_compose_with_plugin_hooks
//! - sidecar_tool_binding_respects_permission_deny_and_allow_dispatch -> sidecar::the_sidecar_tool_runs_only_when_the_permission_plane_allows_it
//!
//! `hya-engine/tests/it/turn_end_and_recovery.rs`
//! - archive_member_and_user_archive_cancel_busy_turn_with_cause_archived -> turn_end::archiving_a_busy_member_cancels_its_turn_with_cause_archived
//! - drain_closes_every_session_turn_with_cause_and_archives_members -> turn_end::shutdown_closes_every_turn_with_cause_shutdown_and_archives_members
//! - interrupting_lead_or_subagent_stops_until_user_acts_and_idle_stops_nothing -> turn_end::user_stop_holds_members_until_the_user_acts, engine::a_stop_that_held_only_hook_work_reports_it_took_effect
//! - queued_resident_resumes_running_aborts_and_repeat_recovery_is_idempotent -> core::restart_recovery_fences_aborts_and_starts_episodes_after_restore, core::repeating_recovery_takes_the_claim_over_and_writes_nothing
//! - resident_recovery_rolls_back_actor_and_root_failure_atomically -> resident_lifecycle::resident_recovery_rolls_back_actor_and_root_failure_atomically
//! - root_mail_and_synthesis_wakes_stopped_during_binding_own_prompt -> supervisor_gaps::a_lead_wake_refused_by_the_restart_stop_is_answered_and_owes_a_restore
//! - sidecar_loss_flushes_resident_text_and_tool_changes -> resident_lifecycle::sidecar_loss_flushes_stream_and_reports_failure_to_parent
//! - stop_cancels_root_child_tools_and_shell_skipping_after_hooks -> engine::stop_interrupts_a_running_tool_and_the_shell_skipping_after_hooks (generic part), supervisor_gaps::the_restart_stop_cancels_a_members_running_tool
//! - user_cancel_does_not_broadcast_while_lead_failure_broadcasts_wrap_up -> turn_end::user_stop_sends_no_leader_failed_mail_while_a_lead_failure_does
//!
//! `hya-engine/tests/it/turn_loop.rs`
//! - concurrent_turns_serialize_queued_cancel_claim_error_and_sibling_concurrency -> engine::concurrent_turns_serialize_queued_cancel_and_claim_error, spawn_admission::member_row_concurrent_batch_registers_residents_that_run_together (sibling turns)
//! - consumed_results_suppress_redundant_synthesis_while_unseen_mail_wakes -> supervisor_gaps::mail_the_lead_read_in_turn_owes_no_synthesis_while_later_mail_does
//! - quiescence_and_mail_queue_behind_leads_active_turn -> core::a_team_formed_inside_the_leads_turn_waits_for_that_turn
//!
//! `hya-engine/tests/it/{catalog_and_agents,permissions_and_tools}.rs`
//! - category_routing_resolution_failover_and_resident_execution -> engine::category_routing_resolution_failover_and_child_execution
//! - session_lifecycle_and_agent_spawn_hooks_fire_best_effort -> engine::session_lifecycle_hooks_fire_best_effort, spawn_point::spawn_point_reaches_every_observer_once_per_member
//!
//! `hya-engine/src/engine/mailbox/tests/{send,view,recovery}.rs`
//! - announce_and_group_posts_reach_direct_reports_and_reject_impersonation_or_leaf -> mail_routing::group_posts_reach_direct_reports_and_a_lead_cannot_announce_for_the_root
//! - cross_unit_relay_through_common_ancestor_arrives -> mail_routing::cross_unit_relay_through_the_common_ancestor_arrives
//! - mail_auth_dm_direction_relative_parent_and_bundle_policy_restrictions -> mail_routing::the_parent_sentinel_reaches_the_direct_parent, channels::send_enforces_policy_user_stop_claim_and_revival
//! - mail_auth_group_vs_dm_with_released_claim_and_terminal_member -> channels::send_enforces_policy_user_stop_claim_and_revival (released claim); channels::channel_gaps::group_mail_skips_terminal_members_and_dm_needs_a_live_claimed_member
//! - mail_auth_non_member_rejected_by_engine_and_send_tool -> mail_routing::a_member_cannot_post_on_a_dm_it_is_not_part_of
//! - mail_auth_rejects_missing_unknown_skip_level_and_unregistered_senders -> channels::channel_gaps::send_refuses_unknown_targets_skip_level_and_unregistered_senders
//! - send_default_routes_by_role -> channels::send_default_routes_by_role
//! - parent_sentinel_routes_direct_parent_dm_for_lazy_root_and_depth_two -> mail_routing::the_parent_sentinel_reaches_the_direct_parent
//! - cursor_cleanup_marks_only_incoming_work_for_wait_and_read -> channels::steer_hook_stages_ack_and_notifies_after_commit (incoming flag); channels::channel_gaps::reading_a_channel_acknowledges_the_inbox_and_flags_only_incoming_mail
//! - steer_skips_archived_members_and_acks_incoming_only -> channels::channel_gaps::steer_skips_archived_members_and_flags_only_incoming_mail
//! - superseded_channel_reader_cannot_advance_the_inbox_cursor -> channel_gaps::a_superseded_reader_cannot_advance_the_inbox_cursor
//! - mail_auth_revival_requires_authorized_parent_and_deduplicates_concurrent_sends -> members_api::concurrent_mail_revives_an_archived_member_once, contract::members_revive_replies_whether_it_revived
//! - resident_stop_commits_before_stale_alias_send_rechecks_the_dm -> channels::channel_gaps::a_send_racing_an_archive_decides_again_and_revives_the_member
//!
//! `hya-engine/src/engine/session_hooks_registration_tests.rs`
//! - archive_stop_and_sidecar_failure_before_first_wake_preserve_directive -> resident_lifecycle::sidecar_start_failure_reports_failure_to_parent
//! - concurrent_siblings_share_one_group_and_all_receive_announce -> team_mail::concurrent_siblings_share_one_group_and_all_receive_an_announcement
//! - dropping_spawn_during_init_hooks_keeps_resident_driver -> core::a_dropped_spawn_call_still_completes_its_admission
//! - failed_registrations_roll_back_main_claims_hooks_and_memory -> spawn_admission::root_registration_failure_leaves_zero_side_effects, spawn_admission::mid_batch_mail_failure_rolls_back_every_member_and_the_main_registration
//! - mail_to_killed_team_waits_for_cleanup_and_restores_main -> channel_gaps::mail_after_a_budget_kill_revives_the_member_and_reaches_the_lead
//! - registered_directive_before_bus_delivery_waits_cancels_and_blocks_quiescence -> core::with_channels_the_directive_is_mailed_by_the_parent
//! - registered_session_start_precedes_hooks_and_batches_initial_mail_wake -> spawn_point::spawn_point_reaches_every_observer_once_per_member, spawn_point::spawn_hook_order_rewritten_user_text_and_single_batched_initial_wake
//! - revive_boundary_bypasses_user_hooks_keeps_latest_context_and_skips_spawn_hook -> spawn_point::revival_skips_the_spawn_point_and_starts_from_one_context_boundary, core::a_wake_through_the_message_hooks_does_not_resume_a_user_stop
//! - revived_resident_ignores_stale_init_hooks -> spawn_point::revival_skips_the_spawn_point_and_starts_from_one_context_boundary
//! - team_turn_and_message_budget_kills_before_first_wake_preserve_directive -> governor::the_message_budget_ends_the_team_and_archives_its_members
//! - wait_after_revived_kill_and_spawn_after_empty_team_kill_reset_state -> supervisor_gaps::a_killed_team_reports_the_kill_and_a_new_spawn_starts_fresh
//!
//! `hya-engine/src/actor/tests.rs`
//! - activation_is_armed_before_bus_delivery_for_live_and_revive -> members_api::activation_settles_reports_revives_ends_and_records_dm_history
//! - activation_rejects_blank_revives_across_lock_race_and_rejects_roster_orphan -> members_api::blank_activation_is_refused_without_a_write, members_api::activation_revives_across_archive_race_and_rejects_roster_orphan
//! - activation_rest_waits_for_followup_mail_live_children_and_skips_consumed_wake -> members_api::activation_settles_reports_revives_ends_and_records_dm_history
//! - activation_waiter_parked_settles_reports_revives_ends_and_records_dm_history -> members_api::activation_settles_reports_revives_ends_and_records_dm_history
//! - concurrent_mail_revives_deduplicate_and_preserve_fast_archive -> members_api::concurrent_mail_revives_an_archived_member_once
//! - ending_fences_parent_sweeps_descendants_racing_spawn_and_roster_orphans -> members_api::ending_archives_descendants_before_the_member_and_keeps_siblings, members_api::child_spawn_racing_parent_subtree_teardown_leaves_zero_live_descendants, resident_lifecycle::shutdown_reconciles_orphan_and_drop_releases_engine_ownership
//! - interactive_turn_release_retires_team_and_shutdown_does_not_retain_engine -> resident_lifecycle::shutdown_reconciles_orphan_and_drop_releases_engine_ownership
//! - list_channels_and_steer_count_incoming_only_ignoring_outgoing_copy -> channels::send_routes_each_address_form_and_list_channel_renders_team_heartbeats
//! - mail_revival_reserves_team_and_falls_back_from_missing_root_agent -> resident_lifecycle::promptless_catalog_agent_keeps_host_base_after_revive
//! - mandatory_parent_delivery_requires_actual_parent_and_own_dm -> mail_routing::the_parent_sentinel_reaches_the_direct_parent
//! - member_name_reservations_release_on_commit_cancel_and_store_failure -> core::handle_namer_mints_unique_leaves_and_releases_reservations, core::handle_reservations_release_on_commit_and_on_a_refused_registration
//! - recovered_episode_ignores_outgoing_dm_and_staged_claim_recovers_root_mail -> resident_lifecycle::restore_prompt_precedes_queued_recovered_main_work
//! - registration_frames_precede_siblings_and_activation_mail -> spawn_admission::member_row_concurrent_batch_registers_residents_that_run_together
//! - resident_mail_live_and_catch_up_deliver_only_incoming_work -> core::channel_gap_tests::live_and_caught_up_mail_wake_a_member_only_for_incoming_work
//! - revival_keeps_preflighted_stage_spec_and_catalog -> resident_lifecycle::workflow_stage_loop_worker_and_verifier_are_residents
//! - root_driver_policy_survives_replacement_and_task_registration -> core::headless_runs_hold_the_root_and_list_live_subagents
//! - slow_team_mail_does_not_block_another_root_and_queue_drops_payloads -> core::channel_gap_tests::a_team_slow_to_route_mail_does_not_hold_back_another_team
//! - stage_activation_keeps_one_supervisor_subscription -> members_api::stage_activation_keeps_one_supervisor_subscription
//! - supervisor_drop_drain_and_last_episode_retire_cleanly -> core::stop_returns_at_the_drain_deadline_when_a_turn_never_ends, resident_lifecycle::shutdown_reconciles_orphan_and_drop_releases_engine_ownership
//! - wait_stalls_forget_ended_episodes_deleted_callers_and_reject_late_or_revived -> wait_reports_a_member_that_stopped_without_a_result_as_stalled, core::wait_stalls_forget_ended_callers_and_episodes_and_refuse_a_stale_claim
//!
//! `hya-engine/src/**` unit tests
//! - archive_adapter_keeps_registered_handles_for_the_subtree (engine/host_runtime.rs) -> gone: `archive_session_tree` has no consumer and was removed
//! - handoff_request_appends_one_prompt_after_the_verbatim_transcript (engine/terminal_handoff.rs) -> core::terminal_handoff_supports_model_and_deterministic_degraded_fallback
//! - reasoning_variants_depth_cap_and_gpt_apply_patch_rules (engine/turn/messages.rs) -> engine::reasoning_variants_and_gpt_apply_patch_rules, visibility::report_is_hidden_at_the_root_and_orchestration_at_the_depth_cap
//! - handoff_uses_provider_published_after_the_first_handoff (engine/turn/provider_snapshot_test.rs) -> supervisor_gaps::the_handoff_model_call_uses_the_last_published_provider
//! - subagent_depth_is_hardcoded_to_two_layers (orchestrator.rs) -> core::governor_enforces_clamped_concurrency_and_fixed_depth
//! - team_quick_reference_rules_tool_resolution_and_filtering (prompt.rs) -> visibility::composed_prompt_tool_hints_resolve_against_offered_tools_and_filter_narrow_sets
//!
//! `hya-app`
//! - multi_agent_enabled_tracks_selection_and_loaded_bundles (code_mode.rs) -> app::code_mode_runtime_executes_with_and_without_multi_agent, e2e `p44` case C
//! - outgoing_directive_does_not_extend_headless_run_after_archive (lead_wrapup.rs) -> headless_run::a_live_member_and_unread_lead_mail_hold_the_headless_run_open
//! - pending_holds_for_unread_mail_live_roster_and_active_workflow_only (lead_wrapup.rs) -> app::pending_holds_for_bundle_work_but_not_open_todos, channels::the_headless_line_counts_the_leads_unread_mail, core::headless_runs_hold_the_root_and_list_live_subagents
//! - engine_build_fences_residents_but_defers_queued_work_until_start (runtime/tests.rs) -> core::restart_recovery_fences_aborts_and_starts_episodes_after_restore
//! - recovered_resident_resolution_and_workdir_invariants (runtime/tests.rs) -> resident_lifecycle::start_recovered_preserves_actor_ended_during_restore, supervisor_gaps::member_turns_run_in_the_recorded_session_workdir
//! - resident_bun_bundle_reuses_one_sidecar_across_two_mailbox_turns (runtime/tests.rs) -> app::fenced_bun_bundle_member_reuses_one_sidecar_across_two_turns
//! - review_drain_joins_late_registration_before_killing_team (runtime/tests.rs) -> core::a_dropped_spawn_call_still_completes_its_admission (admissions run on the supervisor's task set, which `stop` joins)
//! - startup_recovery_rebuilds_executable_resident_sidecar_before_queued_mail (runtime/tests.rs) -> resident_lifecycle::restore_prompt_precedes_queued_recovered_main_work; sidecar::recovery_rebuilds_the_members_sidecar_before_its_queued_mail
//! - global_events_survive_eviction_and_include_resident_sidecar_preturn (runtime_extensions_refresh/tests.rs) -> app::global_events_survive_eviction_and_include_fenced_sidecar_preturn
//! - completed_turn_loss_preserves_done_report_and_live_episode (tests/it/resident_lifecycle.rs) -> resident_lifecycle::completed_turn_loss_preserves_done_report_and_live_episode
//! - root_teardown_during_loss_sidecar_stop_wins_without_report_mail (tests/it/resident_lifecycle.rs) -> core::sidecar_tests::a_root_teardown_during_a_sidecar_loss_archives_for_the_teardown_without_a_report
//! - sidecar_death_after_user_cancel_keeps_episode_held_and_forced_end_keeps_diagnostic (tests/it/resident_lifecycle.rs) -> contract::user_stop_holds_the_member_and_publishes_it_as_user_stopped, core::sidecar_tests::a_sidecar_loss_during_a_user_stop_keeps_the_member_held_without_a_report, core::sidecar_tests::forced_archive_records_sidecar_stop_failure_durably_on_member_finished
//! - sidecar_default_health_and_cached_loss_replacement (tests/it/resident_lifecycle.rs) -> resident_lifecycle::idle_sidecar_loss_drops_handle_and_next_wake_starts_fresh
//! - with_built_engine_starts_recovery_before_body (tests/it/resident_lifecycle.rs) -> resident_lifecycle::restore_prompt_precedes_queued_recovered_main_work
//! - admission_overload_and_registration_failures_leave_zero_side_effects (tests/it/spawn_admission.rs) -> spawn_admission::admission_overload_leaves_zero_side_effects, spawn_admission::root_registration_failure_leaves_zero_side_effects
//! - guidance_is_ephemeral_immutable_and_propagates_across_turns_and_nested_spawns (tests/it/spawn_admission.rs) -> members_api::spawn_guidance_reaches_every_turn_and_nested_members_without_a_write, core::task_gives_its_members_the_calling_turns_guidance
//! - member_row_concurrent_batch_live_provider_and_supervisor_io_shutdown (tests/it/spawn_admission.rs) -> spawn_admission::member_row_concurrent_batch_registers_residents_that_run_together
//! - missing_root_definition_fails_before_admission_for_resident_batch (tests/it/spawn_admission.rs) -> members_api::a_caller_without_a_catalog_definition_cannot_spawn
//! - nested_resident_main_synthesis_keeps_root_definition_and_guidance (tests/it/spawn_admission.rs) -> members_api::spawn_guidance_reaches_every_turn_and_nested_members_without_a_write
//! - queued_spawn_uses_parent_turn_binding_after_catalog_publication (tests/it/spawn_admission.rs) -> spawn_admission::pending_spawn_uses_parent_turn_binding_after_catalog_publication
//!
//! `hya-server`
//! - mail_errors_share_http_and_grpc_client_codes (src/v2/mod.rs) -> server_members::mail_and_member_bundle_api_errors_and_session_busy_match_over_http_and_grpc
//! - subagent_control_refusals_match_over_http_and_grpc (tests/it/v2_grpc_parity.rs) -> server_members::archive_and_steer_refuse_non_members_alike_over_http_and_grpc
//! - member_fork_copies_snapshot_without_mutating_source (tests/it/v2_providers_and_agents.rs) -> server_members::member_fork_is_an_independent_root_and_leaves_the_member_unchanged
//! - member_turns_mutations_and_mail_steering_refused_over_http_and_grpc (tests/it/v2_providers_and_agents.rs) -> server_members::member_turns_and_mutations_are_refused_over_http_and_grpc
//! - delete_session_enforces_team_ownership_and_joins_live_episodes (tests/it/v2_streaming_and_shutdown.rs) -> server_members::deleting_a_member_is_refused_and_deleting_the_root_ends_the_team
//!
//! `hya-tool`
//! - a_rejected_report_leaves_the_latch_unset, an_accepted_report_sets_the_latch_and_a_second_is_rejected_locally, report_round_trips_through_the_plane (src/lifecycle.rs) -> core::a_second_report_in_one_episode_is_refused_and_the_lead_cannot_report
//! - archive_round_trips_the_receipt (src/lifecycle.rs) -> core::archive_cancels_the_member_and_records_the_parent_archive
//! - cancelling_the_tool_call_aborts_the_wait_and_drops_the_request (src/lifecycle.rs) -> core::wait_times_out_on_a_working_member_and_aborts_promptly_on_cancellation
//! - disconnected_plane_fails_fast, gate_rejections_surface_as_input_errors (src/lifecycle.rs) -> core::native_tools_validate_schemas_and_execute, core::spawn_and_lifecycle_tools_session_requirement_overload_and_input_classification
//! - bound_spawn_with_closed_receiver_is_unavailable, full_spawn_queue_fails_fast_with_overload, spawn_queue_capacity_is_clamped_to_tokio_limit, spawn_round_trips_outcomes, spawn_without_session_is_unavailable (src/spawn.rs) -> core::spawn_and_lifecycle_tools_session_requirement_overload_and_input_classification, spawn_admission::admission_overload_leaves_zero_side_effects
//! - task_batch_validation_removed_name_and_overload, task_single_nested_defaults_effort_and_identity (tests/it/agents_channel.rs) -> task_tool::task_batch_validation_and_removed_name_refuse_before_any_spawn, task_tool::task_single_and_batch_result_shapes_and_shared_context
//! - wait_override_selects_mail_aware_or_member_only_variant (tests/it/registry.rs) -> core::wait_schema_description_depends_on_the_mail_wake
//!
//! `hya-multi-agent-core` and `hya-agent-channels-core` (replaced in this branch)
//! - projection_reducer_folds_full_multi_agent_lifecycle, core_written_team_log_replays_to_the_same_team -> core::a_team_log_folds_roster_archive_members_cursors_and_unread_mail, replay::core_supervisor_logs_replay_to_the_same_team
//! - core_written_log_replays_to_the_same_channels_state -> channels::mail_follows_the_members_that_still_take_it, replay::core_supervisor_logs_replay_to_the_same_channels
//! - service_lifecycle_bundle_api_and_wait_work_over_host_runtime -> members_api (all), core::wait_returns_the_report_of_a_member_finishing_during_the_call

mod support;

mod contract;
mod governor;
mod headless_run;
mod replay;
mod spawn_point;
mod task_tool;
mod visibility;

mod nested_spawn_tree;
mod public_delete;
mod resident_lifecycle;
mod spawn_admission;

mod channel_gaps;
mod mail_routing;
mod members_api;
mod report_and_wait;
mod server_members;
mod supervisor_gaps;
mod team_mail;
mod turn_end;
mod wake_admission;

mod sidecar;

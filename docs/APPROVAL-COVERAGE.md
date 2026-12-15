# Approval and delegation test coverage

Every case of the reference's approval and delegation tests (`test/*.test.mjs`, cited by the line of its `test(`),
and the Rust test that carries it. `cli-send-policy` and `mcpb-manifest` belong to the CLI and packaging work and are
not listed.

Totals: 221 cases. 138 were already covered, 73 are ported now (in `crates/tools/tests/approval_sweep_*.rs`), 2 belong
to tools-compose, and 8 wait for CLI commands that Rust does not have yet. Nothing failed, so no bugs were found.

Each of the 138 already covered cases was compared body to body with the reference (setup, action, assertions: what is
refused, what is sent, error text, audit and event entries). 113 are "verified": the Rust test asserts at least what
the reference does. 25 are "strengthened": the Rust test asserted less, and the missing assertions are now new tests in
`approval_sweep_strengthened.rs` (`sweep-s`) and `approval_sweep_strengthened_recipients.rs` (`sweep-sr`). Every row
says which, and for a strengthened one what was missing. All new tests pass.

End to end through the MCP layer (`crates/app/src/tool_layer.rs`, which turns the client's raw answer into accept,
decline or cancel and enforces the approval timeout): `crates/app/tests/elicitation.rs` (`e2e`) starts the built binary
over stdio against a fake Bridge and a fake SMTP server and answers `elicitation/create` itself. It checks accept,
decline and cancel, malformed results and an error reply, a client that never answers on a 1 s timeout (and a yes that
comes too late), and require/elicit with a client that cannot be asked. It checks what reaches the SMTP server and the
audit log. All pass, and tool_layer.rs needed no change.

Abbreviations: `sa` = `crates/tools/tests/sending_approval.rs`, `sd` = `crates/tools/tests/sending_delegation.rs`,
`svc-appr` = `crates/services/tests/approval.rs`, `svc-grants` = `crates/services/tests/grants.rs`,
`sweep-c` / `sweep-g` / `sweep-r` = `crates/tools/tests/approval_sweep_contacts.rs` / `_gates.rs` / `_recipients.rs`,
`sweep-s` / `sweep-sr` = `approval_sweep_strengthened.rs` / `approval_sweep_strengthened_recipients.rs`.

## adversarial-approval-delegation (21: 19 covered, 2 ported now)

| Case | Rust |
|---|---|
| 75 every spelling of confirmed dropped | verified: `sa::every_spelling_of_confirmed_from_the_model_is_dropped` |
| 92 every tool declaring confirmed is in the approval set | ported now: `sweep-g::every_tool_that_declares_confirmed_is_covered_by_the_approval_set` |
| 104 apply_rules dryRun string/number asks | strengthened: `sweep-s::apply_rules_with_dry_run_false_as_a_boolean_still_asks_the_person` (the through-server list left out the boolean false); was `rules_approval::apply_rules_with_every_spelling_of_false_asks_the_person_and_a_preview_does_not`, `svc-appr::apply_rules_every_spelling_of_false_runs_for_real_and_needs_approval` |
| 115 draft edited while asked | verified: `sa::a_draft_edited_while_the_question_is_open_is_not_sent_to_the_new_recipients` |
| 133 hostile arguments | strengthened: `sweep-s::hostile_arguments_to_delete_and_rule_tools_cannot_add_lines_or_fake_labels` (delete_email, bulk_delete and set_rule were not called); was `sa::hostile_arguments_cannot_add_lines_fake_labels_or_blow_up_the_prompt` |
| 150 10 MB argument | verified: `sa::a_10_mb_argument_does_not_stall_the_prompt_or_exceed_its_size` |
| 160 dryRun on every gated send tool | verified: `sa::dry_run_on_every_gated_send_tool_sends_nothing_and_asks_nothing` |
| 173 garbage / throwing client | verified for a failing client: `sa::a_client_that_fails_never_lets_the_call_through`; garbage answers and an error reply, end to end: `e2e::a_client_that_answers_with_garbage_or_an_error_never_lets_the_call_through` (each is refused as "Not approved: the user could not be asked"; an accept with extra fields sends) |
| 193 client that never answers | strengthened: `sweep-s::no_answer_within_the_configured_time_is_a_refusal_and_the_setting_reaches_the_client` (see human-approval 90); was `sa::elicit_no_answer_in_time_is_a_refusal`, `svc-appr::no_answer_in_time_or_a_failing_client_is_a_refusal`; real clock, end to end: `e2e::a_client_that_never_answers_is_refused_on_the_clock_and_a_late_yes_sends_nothing` |
| 202 two gated calls at once | verified: `sa::two_gated_calls_at_once_are_each_decided_by_their_own_answer` |
| 218 elicit on an incapable client | verified: `sa::a_client_without_elicitation_elicit_falls_back_require_fails_closed` |
| 227 30 parallel sends, 2-use grant, two servers | verified: `sd::thirty_parallel_sends_against_a_two_use_grant_over_two_servers_send_exactly_two` |
| 243 recipients dodging matching | verified: `sd::recipients_that_try_to_dodge_matching_are_refused_and_spend_nothing` |
| 266 hand-edited grants.json | verified: `sd::a_hand_edited_grants_file_cannot_widen_what_the_cli_would_have_allowed` |
| 286 stale-clock expiry | verified: `sd::a_stale_clock_expiry_or_one_past_the_30_day_limit_is_never_honoured` |
| 298 no tool or resource touches or mentions grants | list_grants arguments: `delegation::list_grants_shows_what_is_in_force_and_cannot_be_asked_to_change_anything`; tool names and resources ported now: `sweep-g::no_tool_or_resource_mentions_a_grant_but_list_grants` |
| 317 draft edited before the claim | verified: `sd::a_grant_covers_a_draft_only_as_it_is_when_sent` |
| 332 attachment over grants.json | verified: `attachments::through_a_server_no_attachment_tool_reaches_the_state_files`, `drafts_support` (data/grants.json) |
| 350 reply question shows the real address | verified: `sa::the_question_for_a_reply_shows_the_address_the_reply_really_goes_to` |
| 361 set_contact / import_contacts say what changes | strengthened: `sweep-s::set_contact_is_asked_about_by_its_address_and_an_import_without_a_file_is_refused_unasked` (the import with a `vcard` argument and no file was not called); was `contacts_approval::set_contact_the_question_names_…`, `contacts_approval::import_contacts_the_question_names_the_file_…` |
| 373 grant past the 30-day limit | verified: `sd::a_stale_clock_expiry_or_one_past_the_30_day_limit_is_never_honoured`, `svc-grants::a_stored_grant_that_outlives_the_maximum_…` |

## adversarial-approval (8: all covered)

| Case | Rust |
|---|---|
| 66 two parallel approved send_draft | verified: `sa::two_parallel_approved_send_draft_calls_send_the_draft_once` |
| 75 update_draft(field) between question and answer | verified: `sa::send_draft_every_part_of_what_goes_out_is_bound` |
| 85 delete + recreate | verified: `sa::send_draft_delete_and_recreate_between_question_and_answer_sends_nothing` |
| 95 sync_draft_to_remote meanwhile | verified: `sa::send_draft_a_remote_sync_between_question_and_answer_does_not_send_elsewhere` |
| 104 Bcc line not cut | verified: `sa::the_question_keeps_the_bcc_line_and_counts_hidden_recipients`, `svc-appr::many_recipients_are_counted_and_a_bcc_is_not_cut_off` |
| 112 200 recipients counted | verified: same two tests |
| 119 truthy dryRun never sends | verified: `sa::send_draft_truthy_dry_run_spellings_never_send` |
| 127 `__proto__` / constructor keys | verified: `sa::proto_and_constructor_keys_do_not_forge_approval` |

## approval-binding (9: all covered)

| Case | Rust |
|---|---|
| 66 update between question and answer | verified: `sa::send_draft_update_between_question_and_answer_is_refused_and_nothing_is_sent` |
| 81 every part bound | verified: `sa::send_draft_every_part_of_what_goes_out_is_bound` |
| 101 unchanged draft sent | verified: `sa::send_draft_an_unchanged_draft_is_sent_to_who_was_shown` |
| 112 an update that changes nothing | verified: `sa::send_draft_an_update_that_changes_nothing_does_not_stop_a_send` |
| 122 model-supplied digest ignored | verified: `sa::a_model_supplied_digest_field_is_ignored`, `svc-appr::a_model_supplied_digest_field_is_ignored` |
| 140 forged field, ordinary send | verified: `sa::a_forged_field_does_not_break_an_ordinary_approved_send` |
| 149 schedule_draft swap | verified: `sa::schedule_draft_a_swap_between_question_and_answer_queues_nothing` |
| 167 delete_draft swap | verified: `sa::delete_draft_a_swap_between_question_and_answer_keeps_the_draft` |
| 183 approve_plan changed items | verified: `triage::approve_plan_refuses_a_plan_whose_items_changed_after_the_question`, `svc-appr::a_plan_whose_items_changed_after_the_question_is_refused` |

## approval-contacts (40: 4 covered, 36 ported now)

| Case | Rust |
|---|---|
| 43 question names address, name, tags, merge, notes | verified: `contacts_approval::set_contact_the_question_names_the_address_name_tags_merge_target_and_notes` |
| 58 cleared fields said; unchanged not mentioned | ported now: `sweep-c::clearing_a_name_or_notes_is_said_as_such_and_unchanged_fields_are_not_mentioned` |
| 76 hostile name or address | ported now: `sweep-c::a_hostile_name_or_address_cannot_add_lines_and_long_values_are_cut` |
| 90 file named, not its folder; card count | verified: `contacts_approval::import_contacts_the_question_names_the_file_not_its_folder_and_how_many_cards_it_holds` |
| 103 hostile name in the file | ported now: `sweep-c::import_contacts_a_hostile_name_in_the_file_cannot_add_lines` |
| 112 needsApproval table; model's confirmed | server half: `contacts_approval::a_models_confirmed_does_not_stand_in_for_the_persons_answer`; table ported now: `sweep-c::needs_approval_an_import_and_a_set_contact_that_names_or_merges_are_always_asked_about` |
| 128 unreadable file | server half: `contacts_approval::import_contacts_a_file_that_cannot_be_read_is_refused_…`; question half ported now: `sweep-c::an_import_whose_file_cannot_be_read_still_names_the_file_and_says_the_cards_are_unknown` |
| 142 file rewritten after the question | verified: `contacts_approval::import_contacts_a_file_rewritten_after_the_question_is_not_imported` |
| 162 all aliases listed | ported now: `sweep-c::set_contact_all_aliases_are_listed_and_an_empty_list_is_said_to_clear_them` |
| 169 aliases listed, empty list clears | ported now: same test as 162 |
| 194 question = stored, table of cases | ported now: `sweep-c::the_question_shows_exactly_what_is_stored_after_the_call_for_a_table_of_cases` |
| 247 typed is not stored | ported now: `sweep-c::the_question_says_when_what_was_typed_is_not_what_is_stored` |
| 267 mergeWith: both people, first address, name | ported now: `sweep-c::set_contact_with_merge_with_both_people_which_address_is_first_and_the_name_that_remains` |
| 286 unmerge: who stays behind | ported now: `sweep-c::set_contact_unmerge_who_stays_behind_with_the_names_source_and_a_blank_name_is_cleared` |
| 306 unreadable store: effect unknown | ported now: `sweep-c::when_the_contact_store_cannot_be_read_the_question_says_the_effect_is_unknown` |
| 317 import: first 20, effect, More | ported now: `sweep-c::import_contacts_the_first_20_people_as_they_would_be_stored_the_effect_and_how_many_more` |
| 335 import: alias-name and known-person addresses left out | ported now: `sweep-c::import_contacts_a_name_that_is_an_alias_and_addresses_of_a_known_person_are_said_to_be_left_out` |
| 355 merge effect first | ported now: `sweep-c::a_merge_question_shows_its_effect_first_so_twenty_addresses_cannot_push_the_name_out` |
| 371 merge carries tags | ported now: `sweep-c::a_merge_question_shows_tags_that_are_carried_over` |
| 383 refused calls not asked; stale store refused | outcomes: `contacts_approval::a_call_that_would_be_refused_is_not_asked_about`, `…an_alias_taken_while_the_person_decides_is_refused_as_stale`, `…a_merge_whose_other_person_was_renamed_…`, `…an_import_whose_store_changed_…`, `…nothing_changed_meanwhile_so_it_goes_through`; the question lines ported now: `sweep-c::questions_name_what_is_shown_before_the_store_changes_while_the_person_decides` |
| 439 import with long rows | ported now: `sweep-c::an_import_question_with_long_rows_keeps_its_summary_effect_and_more_line` |
| 461 full addresses, every carried tag | ported now: `sweep-c::a_question_shows_addresses_in_full_and_every_tag_a_merge_carries_over` |
| 475 notes before the people a merge started from | ported now: `sweep-c::the_notes_are_shown_before_the_people_a_merge_started_from` |
| 498 More line counts rows shown | ported now: `sweep-c::an_imports_more_line_counts_the_rows_really_shown` |
| 515 store unknown: refused without a question | strengthened: `sweep-c::a_set_contact_whose_effect_cannot_be_worked_out_is_refused_with_honest_wording_and_no_confirmed` (the exact wording, the absent stale-store remark and `confirmed` not being set were not checked); was `svc-appr::set_contact_whose_effect_cannot_be_shown_is_refused_without_a_question` |
| 533 import mistakes keep their reason | `contacts_approval::an_import_with_a_mistake_the_caller_can_fix_gets_its_real_reason`; the full list with the unknown account ported now: `sweep-c::an_unknown_account_and_the_other_import_mistakes_are_refused_with_their_own_reason` |
| 556 lone surrogates replaced | ported now, adapted: `sweep-c::a_name_of_replacement_characters_cannot_push_the_effect_out_of_the_question`. Rust strings cannot hold a lone surrogate (serde_json refuses one in JSON text), so the server half runs on U+FFFD, which is what `wellFormed` makes of one |
| 579 merge over 20 tags refused | ported now: `sweep-c::a_merge_that_would_give_more_than_20_tags_is_refused_naming_the_tags_that_do_not_fit` |
| 596 notes up to 500, cut said | ported now: `sweep-c::the_notes_are_shown_up_to_500_characters_and_the_question_says_when_they_are_cut` |
| 607 worst-case merge keeps the effect line | ported now: `sweep-c::the_worst_case_merge_question_keeps_its_whole_effect_line_with_the_notes_after_it` |
| 637 cleaning idempotent; emoji cut keeps the import mark | ported now: `sweep-c::cleaning_text_is_idempotent_and_a_name_cut_through_an_emoji_keeps_its_import_mark` (the lone-surrogate inputs cannot exist in Rust) |
| 660 over the tag limit can still be renamed | ported now: `sweep-c::a_person_already_over_the_tag_limit_can_still_be_renamed_and_only_a_merge_is_checked` |
| 679 quote-character notes carry the remark | ported now: `sweep-c::notes_made_of_quote_characters_are_cut_to_the_room_left_and_always_carry_the_remark` |
| 707 tag limit counts distinct tags | ported now: `sweep-c::the_tag_limit_counts_distinct_tags_before_and_after_a_merge` |
| 727 joined notes too long refused | ported now: `sweep-c::a_merge_whose_joined_notes_would_not_fit_is_refused_and_shorter_notes_merge_clean` |
| 751 200 aliases, 40 tags | ported now: `sweep-c::a_hand_edited_store_with_200_aliases_and_40_tags_cannot_cut_the_effect_line` |
| 771 notes remark counts what is stored | ported now: `sweep-c::the_notes_remark_counts_what_would_be_stored_and_says_when_the_typed_text_is_longer` |
| 803 remark never cut at the cap | ported now: `sweep-c::the_notes_remark_is_never_cut_off_at_the_cap_whatever_the_account_name_adds` |
| 814 remark counts characters, emoji included | ported now: `sweep-c::the_notes_remark_counts_in_characters_throughout_emoji_included` |
| 823 room for notes only with notes | ported now: `sweep-c::room_for_the_notes_is_kept_only_when_the_call_has_notes` |
| 837 merge shows both organisations | ported now: `sweep-c::a_merge_shows_both_organisations_keeps_the_first_persons_and_says_which_is_not_kept` |
| 886 dropped organisation is bound | ported now: `sweep-c::the_organisation_that_is_not_kept_is_part_of_what_the_answer_is_bound_to` |

## approval-details (18: 12 covered, 6 ported now)

| Case | Rust |
|---|---|
| 49 set_autoresponder effective reply | ported now: `sweep-g::set_autoresponder_the_question_shows_the_effective_reply` |
| 71 answers anyone / nobody new | ported now: `sweep-g::set_autoresponder_without_rules_it_answers_anyone_and_with_a_catch_all_skip_nobody_new` |
| 82 a few fields merged with the stored reply | verified: `templates_and_reminders_autoresponder::the_question_shows_the_reply_merged_with_the_stored_one` |
| 94 hostile text, short question | ported now: `sweep-g::set_autoresponder_hostile_text_cannot_add_lines_and_the_whole_question_stays_short` |
| 106 stored reply changed meanwhile | verified: `templates_and_reminders_autoresponder::a_stored_reply_changed_after_the_question_is_refused_and_an_unchanged_one_is_set` |
| 120 unchanged reply set as shown | verified: same test |
| 138 set_rule from a proposal | strengthened: `sweep-s::the_set_rule_question_from_a_proposal_has_no_hidden_characters` (the hidden-character check was missing); was `rules_approval::set_rule_from_a_proposal_shows_its_name_conditions_every_action_and_the_forwarding_cap` |
| 153 set_rule on an existing rule | verified: `rules_approval::set_rule_on_an_existing_rule_shows_the_stored_rule_…` |
| 170 proposal rewritten meanwhile | verified: `rules_approval::set_rule_from_a_proposal_rewritten_after_the_question_is_refused_…` |
| 182 existing rule changed meanwhile | verified: `rules_approval::set_rule_on_an_existing_rule_changed_after_the_question_is_refused_…` |
| 212 apply_rules counts per rule | verified: `rules_approval::apply_rules_for_real_counts_the_messages_each_rule_matches_and_names_its_actions` |
| 224 apply_rules nothing matching | verified: `rules_approval::apply_rules_with_no_matching_rules_says_so_and_a_preview_is_not_asked_about` |
| 234 bulk_delete by filter | ported now: `sweep-g::bulk_delete_by_filter_names_folder_filter_count_and_the_first_three_subjects` |
| 247 unsynced folder; hostile subject | ported now: `sweep-g::bulk_delete_by_filter_an_unsynced_folder_is_count_unknown_and_a_hostile_subject_stays_on_its_line` (the subject with a line break arrives RFC 2047-encoded, the only way a header can carry one) |
| 258 empty_folder / delete_folder | ported now: `sweep-g::empty_folder_and_delete_folder_name_the_folder_and_how_many_messages_are_in_it` |
| 274 unsubscribe_sender | verified: `sa::unsubscribe_sender_the_question_says_how_and_to_where` |
| 290 respond_to_invite | verified: `sa::respond_to_invite_the_question_names_the_response_organiser_and_event` |
| 304 send_test_email | verified: `sa::send_test_email_the_question_names_recipient_sender_and_message` |

## approval-recipients (8: all covered)

| Case | Rust |
|---|---|
| 59 Reply-To shown and said to differ | verified: `sa::reply_to_email_the_question_shows_reply_to_and_says_it_differs` |
| 75 reply_all recipients, owner left out | verified: `sa::reply_all_email_the_question_lists_the_preview_recipients_without_the_owner` |
| 90 replyAll described as reply-all | verified: `sa::reply_to_email_with_reply_all_is_described_as_a_reply_all` |
| 101 no marker without Reply-To / own address | verified: `sa::no_marker_without_reply_to_or_when_it_is_the_sender_s_own_address` |
| 113 several Reply-To listed | verified: `sa::several_reply_to_addresses_are_all_listed` |
| 121 unreadable message: recipients unknown | verified: `sa::a_message_that_cannot_be_read_says_the_recipients_are_unknown` |
| 130 hostile Reply-To | verified: `sa::a_hostile_reply_to_is_cleaned_and_cannot_add_a_line` |
| 140 forward: comma list and sending address | verified: `sa::forward_email_shows_every_address_of_a_comma_list_and_the_sending_address` |

## audit-gates (5: 5 ported now)

| Case | Rust |
|---|---|
| 62 after a high-risk message, each tool asks then runs | send_test_email: `sa::after_a_high_risk_message_send_test_email_asks_for_confirmation_and_then_runs`; trash_email, update_message_flags, bulk_update_flags, flag_thread ported now: `sweep-g::after_a_high_risk_message_the_flag_and_trash_tools_ask_for_confirmation_and_then_run` |
| 85 another flag or a dry run stays outside | ported now: `sweep-g::adding_another_flag_or_a_dry_run_stays_outside_the_gate` |
| 96 approval asks about trash_email | ported now: `sweep-g::protonmail_approval_asks_about_trash_email_as_it_does_about_a_batch_trash` |
| 104 changing a switched-on reply so it sends | in part in `templates_and_reminders_autoresponder::a_draft_only_reply_needs_no_confirmation_unless_a_rule_replies`; whole sequence ported now: `sweep-g::changing_a_switched_on_automatic_reply_so_that_it_sends_needs_confirmation` |
| 125 read-only refuses changes, still switches off and deletes rules | in part in `templates_and_reminders_autoresponder::switching_the_autoresponder_on_is_gated_…`; whole case ported now: `sweep-g::read_only_mode_refuses_to_change_the_automatic_reply_but_still_switches_it_off_and_deletes_rules` |

## delegation-gate (18: 15 covered, 1 ported now, 2 belong to tools-compose)

| Case | Rust |
|---|---|
| 82 covered send spends one use until used up | verified: `sd::with_approval_required_a_covered_send_spends_one_use_each_time_until_used_up` |
| 114 confirmation after a refused or missing grant | verified: `sd::the_confirmation_after_a_refused_or_missing_grant_is_the_usual_one` |
| 155 delegation off | verified: `sd::delegation_off_is_today_s_behaviour_grants_or_not` |
| 180 tool listed and every recipient on it | verified: `sd::a_grant_covers_a_call_only_when_its_tool_is_listed_and_every_recipient_is_on_it` |
| 212 expired or revoked grant | verified: `sd::an_expired_or_revoked_grant_covers_nothing` |
| 227 tainted session still needs the person | strengthened: `sweep-s::the_steering_message_is_rated_high_and_a_yes_from_the_person_sends_without_spending` (the high risk rating and the sent count after the person's yes were not checked); was `sd::a_session_that_read_steering_mail_still_needs_the_person` |
| 259 read-only, send switch, allow-list | verified: `sd::a_grant_never_overrides_read_only_the_send_switch_or_the_outbound_restriction` |
| 274 only the six sending tools | strengthened: `sweep-s::a_grant_never_covers_the_non_sending_tools_and_does_not_widen_allowed_actions` (five of the eight tools, the person being asked each time, archive_email and the empty allowed-actions list were missing); was `sd::a_grant_never_covers_the_other_send_tools_and_an_edited_file_is_read_back_narrow` |
| 305 each grantable tool through its gate | verified: `sd::every_grantable_tool_is_covered_through_its_own_gate_and_the_claim_sees_the_same_recipients` |
| 336 undo window spends when queued | verified: `sd::a_send_with_an_undo_window_spends_its_use_when_queued_and_a_dry_run_spends_none` |
| 351 draft changed between gate and send | tools-compose (needs a hook between the gate and the send) |
| 375 session tainted between gate and send | tools-compose (needs a hook between the gate and the send) |
| 394 race for the last use | verified: `sd::two_calls_racing_for_the_last_use_one_goes_out` |
| 405 list_grants | strengthened: `sweep-s::list_grants_counts_down_the_remaining_uses_after_a_covered_send` (remainingUses after a covered send was not checked); was `delegation::list_grants_shows_what_is_in_force_and_cannot_be_asked_to_change_anything` |
| 429 get_runtime_status reports delegation | ported now: `sweep-g::get_runtime_status_reports_the_approval_and_delegation_settings` |
| 437 forward grant, own account only | verified: `sd::a_forward_grant_covers_only_a_message_of_its_own_account` |
| 469 reply grant, own account only | verified: `sd::a_reply_grant_covers_only_a_message_of_its_own_account` |
| 484 scheduled send carries what was scheduled | strengthened: `sweep-s::a_scheduled_send_ignores_every_edit_made_to_its_draft_afterwards` (the edit taking effect on the draft, and the edited fields staying out of the send, were not checked); was `sd::a_scheduled_send_carries_what_it_was_scheduled_with` |

## delegation-grants (21: 11 covered, 3 ported now, 7 wait for the CLI)

| Case | Rust |
|---|---|
| 33 exact ASCII-lowercased recipients | verified: `pmb-core delegation::tests::recipients_are_exact_ascii_lowercased_addresses` |
| 54 every recipient must match | verified: `pmb-core delegation::tests::a_call_is_covered_only_when_every_recipient_matches` |
| 67 the six grantable tools | verified: `pmb-core delegation::tests::grantable_tools_and_env` |
| 72 limits checked, owner-only file | verified: `svc-grants::a_grant_is_made_with_its_limits_checked_and_kept_in_an_owner_only_file` |
| 103 one use per send, refused after maxUses | strengthened: `sweep-s::the_grant_file_stays_owner_only_after_uses_are_spent` (the file mode after the use writes was not checked); was `svc-grants::each_send_spends_exactly_one_use_and_a_grant_is_refused_after_max_uses` |
| 122 expired, revoked, not covering | verified: `svc-grants::an_expired_revoked_or_not_covering_grant_is_never_claimed` |
| 150 the one that lapses first is spent first | verified: `svc-grants::of_several_grants_the_one_that_lapses_first_is_spent_first` |
| 160 tampered or damaged store | verified: `svc-grants::a_store_that_was_tampered_with_or_damaged_honours_nothing_it_should_not` |
| 197 lifetime over the maximum / unreadable creation | verified: `svc-grants::a_stored_grant_that_outlives_the_maximum_or_has_no_readable_creation_time_is_not_honoured` |
| 219 two processes racing for the last use | verified: `svc-grants::writers_racing_for_the_last_uses_are_given_each_use_once` |
| 238 two whole servers racing | verified: `sd::thirty_parallel_sends_against_a_two_use_grant_over_two_servers_send_exactly_two` |
| 261 no tool can make, change or revoke a grant | ported now: `sweep-g::no_tool_can_make_change_or_revoke_a_grant` (the source check allows only `services/src/grant.rs` and the CLI, `app/src/cli.rs` / `app/src/commands.rs`) |
| 282 PROTONMAIL_DELEGATION parsed; in the status | `pmb-core config::tests::approval_and_delegation_switches` had on and the typo; the default, blank, padded and `${user_config…}` spellings ported now: `sweep-g::protonmail_approval_and_delegation_are_parsed_from_the_environment`; status: `sweep-g::get_runtime_status_reports_the_approval_and_delegation_settings` |
| 341 grant-list from a script; create/revoke need a terminal | CLI: belongs to the CLI port (grant-create, grant-list and grant-revoke now live in `crates/app/src/commands.rs`) |
| 399 terminal check wants stdin and stdout | CLI (as above) |
| 407 grant-create shows the grant, phrase typed back | CLI (as above) |
| 438 grant-revoke shows the grant, id typed back | CLI (as above) |
| 465 hostile note in CLI output | CLI (as above) |
| 496 grant-create names its account | CLI (as above) |
| 521 expiry as a span or a timestamp | CLI (`parseGrantExpiry` has no Rust counterpart yet) |
| 531 what is said about the boundary is true | ported now: `sweep-g::what_is_said_about_the_boundary_is_true` |

## gate-argument-parsing (9: 6 covered, 3 ported now)

| Case | Rust |
|---|---|
| 28 apply_rules: every false spelling gated | verified: `svc-appr::apply_rules_every_spelling_of_false_runs_for_real_and_needs_approval`, `pmb-core mail_security::tests::gate_arguments_are_read_with_the_handlers_parser` |
| 45 dryRun on the other gated tools | ported now: `sweep-g::dry_run_on_the_other_gated_tools_true_like_spellings_preview_and_everything_else_is_gated` |
| 64 undeclared dryRun ignored | ported now: `sweep-g::a_dry_run_the_tool_does_not_declare_is_still_ignored_whatever_its_spelling` |
| 72 enabled switch-off in every spelling | verified: `svc-appr::a_switch_off_of_set_rule_or_set_autoresponder_passes_in_every_spelling`, `pmb-core mail_security::tests::gate_arguments_are_read_with_the_handlers_parser` |
| 89 active read with the handlers' parser | verified: `pmb-core mail_security::tests::gate_arguments_are_read_with_the_handlers_parser` |
| 97 batch/thread action read like the handler | verified: `svc-appr::a_padded_destructive_action_is_asked_about_like_a_plain_one`, `pmb-core mail_security::tests::the_gate_applies_only_through_declared_arguments` |
| 119 permanent read like the handler | verified: `svc-appr::the_question_reads_permanent_the_way_the_handler_does` |
| 153 through a server: apply_rules dryRun 'false' | verified: `rules_approval::apply_rules_with_every_spelling_of_false_asks_the_person_and_a_preview_does_not` |
| 171 through a server: padded action | ported now: `sweep-g::through_a_server_a_padded_action_is_asked_about_like_a_plain_one` |

## human-approval (13: 11 covered, 2 ported now)

| Case | Rust |
|---|---|
| 54 approval off | verified: `sa::approval_off_asks_nothing_and_confirmed_works_as_before` |
| 68 elicit: accept | verified: `sa::elicit_an_accepting_person_lets_the_call_through_without_confirmed` |
| 77 elicit: decline or dismiss | verified: `sa::elicit_a_declining_or_dismissing_person_wins_over_confirmed` |
| 90 elicit: no answer in time | strengthened: `sweep-s::no_answer_within_the_configured_time_is_a_refusal_and_the_setting_reaches_the_client` (the port had the fake client return Timeout itself; the configured timeout reaching the client was not checked); was `sa::elicit_no_answer_in_time_is_a_refusal` |
| 99 client without elicitation | strengthened: `sweep-s::under_require_calls_that_need_no_approval_pass_without_a_question` (get_runtime_status under require with no elicitation was not called); was `sa::a_client_without_elicitation_elicit_falls_back_require_fails_closed` |
| 117 require asks every time | verified: `sa::require_with_a_capable_client_asks_every_time_and_ignores_confirmed` |
| 128 only gated calls asked | strengthened: `sweep-s::under_require_calls_that_need_no_approval_pass_without_a_question` (the read (get_runtime_status) was not called); was `sa::only_gated_calls_are_asked_a_preview_passes_without_a_question` |
| 137 hostile subject | strengthened: `sweep-s::a_hostile_subject_leaves_no_control_format_or_separator_character_in_the_question` (the hidden-character check covered four characters, not the Cc/Cf/Zl/Zp classes); was `sa::a_hostile_subject_cannot_add_lines_or_hide_behind_control_characters` |
| 154 draft described from the store | verified: `sa::a_draft_is_described_from_the_stored_draft_not_from_the_call` |
| 167 get_runtime_status shows the setting | ported now: `sweep-g::get_runtime_status_reports_the_approval_and_delegation_settings` |
| 176 PROTONMAIL_APPROVAL parsed, typo an error | `pmb-core config::tests::approval_and_delegation_switches` (default, padded, typo); `${user_config…}` ported now: `sweep-g::protonmail_approval_and_delegation_are_parsed_from_the_environment`; sanitized default: `pmb-core runtime_policy::tests::sanitized_config_keeps_policy_flags` |
| 196 which calls need approval | verified: `svc-appr::which_calls_need_approval` |
| 211 cleanForPrompt | verified: `svc-appr::clean_for_prompt_strips_control_and_bidi_characters_joins_lines_and_cuts` |

## runtime-policy (11: all covered, `pmb-core runtime_policy::tests`)

| Case | Rust |
|---|---|
| 35 read-only blocks send and mailbox actions | verified: `read_only_blocks_send_and_mailbox_actions` |
| 46 allowed actions enforced | verified: `allowed_actions_are_enforced` |
| 56 sanitized config | verified: `sanitized_config_keeps_policy_flags` |
| 86, 93, 105 confirmDestructive | verified: `destructive_confirmation` |
| 117, 134, 143, 148, 153 ensureFlagChangeAllowed | verified: `flag_changes_follow_the_named_actions` |

## followup-guards (2: 1 covered, 1 half covered and half waiting for the CLI)

| Case | Rust |
|---|---|
| 11 moving to Trash gated like trashing | verified: `pmb-core mail_security::tests::moving_to_trash_is_gated_like_trashing`, `svc-appr::moving_to_trash_needs_approval_like_trashing` |
| 32 unreadable certificate pin; wizard writes an absolute path | the pin, verified: `pmb-core config::tests::tls_pin_and_embeddings`; the wizard: CLI (`setup-claude-desktop`'s environment builder is not ported) |

## event-flood (5: 4 covered, 1 ported now)

| Case | Rust |
|---|---|
| 22 a burst of mail.new keeps send.failed | verified: `stores_events::a_burst_of_mail_new_does_not_push_a_real_send_failed_out` |
| 34 per-sender and hourly limit, overflow event | verified: `stores_events::mail_new_per_sender_cap_folds_the_excess_into_one_overflow_event` |
| 51 newest important events survive rotation | verified: `stores_events::the_newest_important_events_survive_any_flood_and_the_floor_is_per_type` |
| 70 detail cleaned, capped, untrusted | verified: `stores_events::detail_is_cleaned_capped_and_untrusted` |
| 84 instruction in detail flagged, taints | ported now: `sweep-g::an_instruction_phrase_in_an_event_detail_is_flagged_and_taints_the_session` |

## recipient-resolution (33: 19 covered, 14 ported now)

| Case | Rust |
|---|---|
| 88 aliases set, shown, replaced, cleared | ported now: `sweep-r::aliases_are_set_shown_by_find_contact_replaced_and_cleared_with_an_empty_list` |
| 103 alias limits; one person per alias | ported now: `sweep-r::aliases_at_most_10_of_1_to_40_characters_no_address_and_one_person_per_alias` |
| 132 aliases alone count; unmerge on its own | ported now: `sweep-r::only_aliases_counts_as_a_change_and_tags_and_notes_cannot_ride_along_with_unmerge` |
| 143 exact alias or name | verified: `recipient_resolver::an_exact_alias_or_name_case_and_diacritics_ignored`, `contacts_resolve::an_exact_alias_or_name_case_and_diacritics_ignored` |
| 164 Polish inflection | strengthened: `sweep-sr::through_the_tool_an_inflection_is_one_fit_and_two_kowalskis_are_named` (multipleFits for the inflection was not checked through the tool); was `recipient_resolver::a_polish_inflection_finds_the_name_or_alias_and_a_short_start_is_only_possible` |
| 184 nameMatch | verified: `pmb-core recipient_match::tests::name_match_states_what_it_accepts` |
| 198 several likely people: multipleFits | strengthened: `sweep-sr::through_the_tool_an_inflection_is_one_fit_and_two_kowalskis_are_named` (which two people share the surname was not checked); was `contacts_resolve::more_than_one_likely_person_is_flagged_as_multiple_fits_and_nothing_is_picked`, `recipient_resolver::several_fitting_people_are_ranked_and_nothing_is_picked` |
| 217 typo matched against saved addresses | verified: `recipient_resolver::an_address_with_a_typo_is_matched_against_saved_addresses_only`, `contacts_resolve::…` |
| 243 unknown query is an empty list | verified: `recipient_resolver::an_unknown_query_is_an_empty_list`, `contacts_resolve::an_unknown_query_is_an_empty_list_and_a_bad_query_is_refused` |
| 253 invalid recipient fails with suggestions | verified: `recipient_resolver::an_invalid_recipient_fails_with_suggestions_and_nothing_is_substituted` |
| 286 at most three suggestions | verified: `recipient_resolver::at_most_three_suggestions_are_added` |
| 295 read-only tool, reader not core | ported now: `sweep-r::resolve_recipient_is_a_read_only_tool_in_the_reader_profile_not_in_core` |
| 311 merge cannot redirect a nickname | strengthened: `sweep-sr::through_the_tool_a_merged_nickname_needs_an_address_choice` (the merge was seeded, not done through set_contact; askBeforeUse and the note were not checked); was `recipient_resolver::a_person_with_several_addresses_is_never_offered_with_one_address` |
| 342 several addresses listed | verified: `recipient_resolver::a_person_with_several_addresses_found_by_name_lists_all_of_them` |
| 351 corrupt alias dropped on load | ported now: `sweep-r::a_corrupt_alias_in_the_store_file_is_dropped_on_load_and_does_not_crash_anything` |
| 371 alias may not be another person's name | ported now: `sweep-r::an_alias_may_not_be_the_name_of_another_person_in_any_case_accent_or_width` |
| 384 full-width folds, other alphabets do not | ported now: `sweep-r::full_width_letters_fold_to_the_plain_ones_and_letters_of_another_alphabet_do_not` |
| 396 merge over 10 aliases refused | ported now: `sweep-r::a_merge_that_would_give_more_than_10_aliases_is_refused_naming_the_ones_that_do_not_fit` |
| 412 imported names labelled | strengthened: `sweep-sr::imported_names_are_labelled_and_stay_likely_until_the_user_names_the_person` (find_contact's nameSource and a user-set name becoming saved were not checked); was `recipient_resolver::an_imported_name_is_labelled_and_never_an_exact_match_on_its_own` |
| 428 imported name never exact | strengthened: `sweep-sr::imported_names_are_labelled_and_stay_likely_until_the_user_names_the_person` (restating an imported name (staying likely) and askBeforeUse were not checked); was same test |
| 451 unmerge cannot launder an imported name | ported now: `sweep-r::an_unmerge_cannot_turn_an_imported_name_into_a_trusted_one_by_restating_it` |
| 468 approval off: alias stored at once | ported now: `sweep-r::with_approval_off_set_contact_stores_an_alias_at_once_and_it_resolves` |
| 475 import leaves out an alias-name | ported now: `sweep-r::an_import_leaves_out_a_name_that_is_another_persons_alias_and_says_so` |
| 491 hint from the call's account | strengthened: `sweep-sr::with_two_accounts_the_tool_labels_each_candidate_and_a_named_account_keeps_its_hint` (resolve_recipient with an account argument was called as a function, not the tool); was `recipient_resolver::the_hint_comes_from_the_contacts_of_the_account_the_call_works_on` |
| 512 malformed header recipient | strengthened: `sweep-sr::a_malformed_recipient_error_is_one_clean_short_line_and_keeps_the_original_entry` (the error itself (one line, short, original entry kept) was not checked); was `recipient_resolver::a_malformed_recipient_from_a_header_is_one_clean_short_line_in_the_hint` |
| 529 hidden characters never shown | verified: `recipient_resolver::an_address_with_hidden_characters_never_appears_in_a_result_or_a_hint` |
| 557 mail index never a source | strengthened: `sweep-sr::the_mail_index_is_never_a_source_of_recipients_even_when_it_holds_poisoned_mail` (the index held no poisoned mail, so the case could not fail); was `recipient_resolver::mail_is_never_a_source_of_recipients_and_a_saved_contact_is_not_hidden` |
| 573 poisoned index changes nothing | strengthened: `sweep-sr::with_a_saved_contact_the_poisoned_index_changes_nothing` (the index held no poisoned mail; the note and the typed lookalike draft were not checked); was same test |
| 595 unmerge leaves no name behind unless asked | ported now: `sweep-r::unmerging_leaves_no_name_or_aliases_behind_unless_the_same_call_says_so` |
| 617 undoing a merge the right way round | ported now: `sweep-r::undoing_a_merge_the_right_way_round_keeps_the_name_when_the_call_restates_it` |
| 629 name equal to another's alias refused | ported now: `sweep-r::a_display_name_equal_to_another_persons_alias_is_refused_naming_that_person` |
| 641 hand-edited store cleaned on load | verified: `recipient_resolver::a_hand_edited_store_is_cleaned_on_load` |
| 658 two accounts: hint stays in its account | strengthened: `sweep-sr::with_two_accounts_the_tool_labels_each_candidate_and_a_named_account_keeps_its_hint` (the named account and the tool labelling both accounts were not checked); was `recipient_resolver::with_two_accounts_a_hint_never_offers_the_other_accounts_addresses` |

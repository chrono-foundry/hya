use futures::future::BoxFuture;
use super::*;
use hya_native_v3_wire::domain::ToolCallId;

fn file(tool: &str, action: Action, path: &str) -> Invocation {
    let fallback = if action == Action::Read {
        Mode::Allow
    } else {
        Mode::Ask
    };
    Invocation::tool(tool, fallback).with_resource(action, Resource::Path(path.into()))
}

fn entry<'a>(
    tool: &'a str,
    permission: crate::tool::ToolPermission,
    invocation: &'a Invocation,
) -> crate::tool::permission_batch::BatchInvocation<'a> {
    crate::tool::permission_batch::BatchInvocation {
        call: ToolCallId::new(),
        invocation,
        tool,
        permission,
        own_call: false,
        input: None,
    }
}

#[test]
fn generated_batches_match_single_decisions_in_model_order() {
    use crate::tool::ToolPermission::{Command, ReadOnly, Tool};
    use std::os::unix::fs::symlink;

    let temp = std::env::temp_dir().join(format!("hya-batch-cases-{}", SessionId::new()));
    let root = temp.join("repo");
    let outside = temp.join("outside");
    std::fs::create_dir_all(&root).unwrap();
    std::fs::create_dir(&outside).unwrap();
    std::fs::write(root.join(".env"), "").unwrap();
    symlink(".env", root.join("config")).unwrap();
    symlink(outside.join("missing"), root.join("dangling")).unwrap();

    let inputs = [
        ("read", ReadOnly, file("read", Action::Read, "config")),
        ("read", ReadOnly, file("read", Action::Read, "regular")),
        ("read", ReadOnly, file("read", Action::Read, "dangling")),
        ("edit", Tool, file("edit", Action::Edit, "dangling")),
        ("edit", Tool, file("edit", Action::Edit, "src/lib.rs")),
        ("bash", Command, Invocation::command("bash", "git status")),
        (
            "bash",
            Command,
            Invocation::command("bash", "git status && git status"),
        ),
        (
            "bash",
            Command,
            Invocation::command("bash", "git status $(git push)"),
        ),
    ];
    for mode in [
        PermissionModel::Default,
        PermissionModel::Strict,
        PermissionModel::AcceptEdits,
        PermissionModel::DontAsk,
        PermissionModel::Bypass,
    ] {
        for rule_bits in 0..8 {
            let policy = snapshot(
                PermissionRuleSpec {
                    default_mode: mode,
                    deny: if rule_bits & 1 != 0 {
                        vec!["Read(.env)".into(), "Bash(git push)".into()]
                    } else {
                        vec![]
                    },
                    ask: if rule_bits & 2 != 0 {
                        vec!["Read(regular)".into()]
                    } else {
                        vec![]
                    },
                    allow: if rule_bits & 4 != 0 {
                        vec![
                            "Bash(git status *)".into(),
                            format!("ExternalDir({})", outside.display()),
                        ]
                    } else {
                        vec![]
                    },
                    ..PermissionRuleSpec::default()
                },
                &root,
            );
            let cases = (0..61).map(|i| (i * 13 + rule_bits) % inputs.len());
            let calls: Vec<_> = cases
                .clone()
                .map(|i| {
                    let (tool, permission, invocation) = &inputs[i];
                    entry(tool, *permission, invocation)
                })
                .collect();
            let mut expected = (Vec::new(), Vec::new(), Vec::new());
            for (i, call) in cases.zip(&calls) {
                let mut primary =
                    ResolvedSubject::invocation(call.invocation, Some(&root), &mut resolve_path);
                let external = if matches!(i, 2 | 3) {
                    primary.file_edit = false;
                    let resource = Resource::Path(outside.join("*").to_string_lossy().into_owned());
                    let subject = ResolvedSubject::resource(
                        &Action::ExternalDirectory,
                        &resource,
                        Some(&root),
                        &mut resolve_path,
                    );
                    policy.decide(&subject)
                } else {
                    Mode::Allow
                };
                match (policy.decide(&primary), external) {
                    (Mode::Deny, _) | (_, Mode::Deny) => expected.1.push(call.call),
                    (Mode::Ask, _) | (_, Mode::Ask) => expected.2.push(call.call),
                    _ => expected.0.push(call.call),
                }
            }
            let mut resolutions = HashMap::new();
            let before = crate::tool::project_scope::filesystem_ops();
            let resolved = policy.resolve_step(&calls, &root);
            // The same four targets occur throughout all 61 calls.
            assert!(crate::tool::project_scope::filesystem_ops() - before < 20);
            let before = crate::tool::project_scope::filesystem_ops();
            let batch = policy.batch_decide(resolved);
            assert_eq!(crate::tool::project_scope::filesystem_ops(), before);
            assert_eq!(
                (
                    batch.allowed.iter().map(|item| item.0).collect::<Vec<_>>(),
                    batch.denied.iter().map(|item| item.0).collect::<Vec<_>>(),
                    batch
                        .needs_approval
                        .iter()
                        .map(|item| item.call)
                        .collect::<Vec<_>>()
                ),
                expected,
                "{mode:?}, rules {rule_bits}",
            );
            for pending in batch.needs_approval {
                for key in pending.groups {
                    *resolutions.entry(key).or_insert(0) += 1;
                }
            }
            for group in batch.groups {
                assert_eq!(resolutions[&group.key], group.members.len());
            }
        }
    }
    std::fs::remove_dir_all(temp).unwrap();
}

#[test]
fn compound_commands_keep_exact_group_identity() {
    let root = Path::new("/");
    let policy = snapshot(PermissionRuleSpec::default(), root);
    let commands = [
        "git status --short",
        "git status --porcelain",
        "git status $(echo secret)",
        "git status `echo secret`",
        "git status <input",
        "git status >output",
        "git status | cat",
        "git status;",
        "git status && git status",
        "git status || git status",
        "TEST=1 git status",
        "git status *",
        "git status\ngit status",
    ];
    let invocations: Vec<_> = commands
        .iter()
        .map(|s| Invocation::command("bash", *s))
        .collect();
    let calls: Vec<_> = invocations
        .iter()
        .map(|inv| entry("bash", crate::tool::ToolPermission::Command, inv))
        .collect();
    let batch = policy.batch_decide(policy.resolve_step(&calls, root));
    assert_eq!(batch.groups.len(), commands.len() - 1);
    assert_eq!(batch.groups[0].key.pattern, "git status *");
    assert_eq!(batch.groups[0].members, [calls[0].call, calls[1].call]);
    for (group, exact) in batch.groups[1..].iter().zip(&commands[2..]) {
        assert_eq!(group.key.pattern, *exact);
        assert_ne!(group.key, batch.groups[0].key);
    }
}

#[tokio::test]
async fn external_and_provider_approvals_are_concrete_and_call_scoped() {
    use crate::tool::ToolPermission::{Mcp, Tool};
    use crate::tool::permission::Decision;

    let temp = std::env::temp_dir().join(format!("hya-batch-approval-{}", SessionId::new()));
    let root = temp.join("repo");
    let outside = temp.join("outside");
    std::fs::create_dir_all(&root).unwrap();
    std::fs::create_dir_all(outside.join("nested")).unwrap();
    let outside_file = outside.join("file");
    std::os::unix::fs::symlink(&outside_file, root.join("link")).unwrap();

    let policy = snapshot(PermissionRuleSpec::default(), &root);
    let touched = file("edit", Action::Edit, "link");
    let mcp = Invocation::mcp("namespace__mcp__server__find");
    let plugin = Invocation::tool("example__lookup", Mode::Ask);
    let fetch = Invocation::tool("webfetch", Mode::Ask).with_resource(
        Action::WebFetch,
        Resource::Url("https://EXAMPLE.com:8443/foo".into()),
    );
    let calls = [
        entry("edit", Tool, &touched),
        entry("namespace__mcp__server__find", Mcp, &mcp),
        entry("example__lookup", Tool, &plugin),
        entry("webfetch", Tool, &fetch),
    ];
    let batch = policy.batch_decide(policy.resolve_step(&calls, &root));
    assert_eq!(batch.needs_approval[0].groups.len(), 2);
    assert_eq!(batch.groups[1].key.tool, "ExternalDir");
    assert_eq!(batch.groups[1].key.pattern, outside.to_string_lossy());
    assert_eq!(
        batch.groups[0].key.pattern,
        outside.join("*").to_string_lossy()
    );
    assert_eq!(batch.groups[2].key.tool, "namespace__mcp__server__find");
    assert_eq!(batch.groups[3].key.pattern, "example:lookup");
    assert_eq!(batch.groups[4].key.pattern, "https://example.com:8443/*");

    let (plane, mut asks) = PermissionPlane::new(PermissionRules::default());
    let plane = plane
        .with_permission_workdir(root.clone())
        .with_policy_evaluator(Arc::new(policy));
    let current: PolicyView = Arc::new({
        let plane = plane.clone();
        move || (1, plane.clone())
    });
    let prompts = async {
        for action in [
            Action::Edit,
            Action::ExternalDirectory,
            Action::Mcp,
            Action::Tool,
            Action::WebFetch,
        ] {
            let ask = asks.recv().await.unwrap();
            assert_eq!(ask.action, action);
            ask.reply.send(Decision::AllowOnce).unwrap();
        }
    };
    let approved = async {
        for (pending, call) in batch.needs_approval.into_iter().zip(calls) {
            let mut consent = crate::tool::permission_batch::CallConsent::default();
            let mut approval = Some(pending.approval);
            let plane = loop {
                let mut next = approval.take().unwrap_or_else(|| {
                    let snapshot = snapshot(PermissionRuleSpec::default(), &root);
                    snapshot
                        .batch_decide(snapshot.resolve_step(std::slice::from_ref(&call), &root))
                        .needs_approval
                        .remove(0)
                        .approval
                });
                if let Some(plane) = next
                    .authorize_next(
                        plane.clone(),
                        call.invocation,
                        PermissionModel::Default,
                        1,
                        current.clone(),
                        &mut consent,
                        false,
                    )
                    .await
                    .unwrap()
                {
                    break plane;
                }
            };
            match call.tool {
                "edit" => {
                    assert!(
                        plane
                            .is_resource_allowed(
                                Action::ExternalDirectory,
                                &Resource::Path(outside.join("*").to_string_lossy().into_owned())
                            )
                            .await
                    );
                    assert!(
                        !plane
                            .is_resource_allowed(
                                Action::ExternalDirectory,
                                &Resource::Path(
                                    outside.join("nested/*").to_string_lossy().into_owned()
                                )
                            )
                            .await
                    );
                }
                "webfetch" => {
                    assert!(
                        !plane
                            .is_resource_allowed(
                                Action::WebFetch,
                                &Resource::Url("https://other.example/foo".into())
                            )
                            .await
                    );
                }
                _ => {
                    let (action, resource) = if call.permission == Mcp {
                        (
                            Action::Mcp,
                            Resource::Command("mcp__namespace_server__find".into()),
                        )
                    } else {
                        (Action::Tool, Resource::Tool(call.tool.into()))
                    };
                    assert!(plane.is_resource_allowed(action, &resource).await);
                }
            }
        }
    };
    tokio::time::timeout(std::time::Duration::from_secs(5), async {
        tokio::join!(prompts, approved);
    })
    .await
    .unwrap();
    assert!(asks.try_recv().is_err());
    std::fs::remove_dir_all(temp).unwrap();
}

fn file_batch(
    run: impl FnOnce(
        &CompiledPermissionSnapshot,
        &[crate::tool::permission_batch::BatchInvocation<'_>],
        &Path,
    ),
) {
    let root = std::env::temp_dir().join(format!("hya-batch-files-{}", SessionId::new()));
    std::fs::create_dir_all(&root).unwrap();
    let invocations: Vec<_> = (0..2560)
        .map(|i| {
            let path = format!("file-{i:04}");
            std::fs::write(root.join(&path), "").unwrap();
            file("edit", Action::Edit, &path)
        })
        .collect();
    let calls: Vec<_> = invocations
        .iter()
        .map(|inv| entry("edit", crate::tool::ToolPermission::Tool, inv))
        .collect();
    let policy = snapshot(PermissionRuleSpec::default(), &root);
    run(&policy, &calls, &root);
    std::fs::remove_dir_all(root).unwrap();
}

#[test]
fn batch_2560_files_form_one_group() {
    file_batch(|policy, calls, root| {
        let batch = policy.batch_decide(policy.resolve_step(calls, root));
        assert_eq!(batch.needs_approval.len(), 2560);
        assert_eq!(batch.groups.len(), 1);
        assert_eq!(batch.groups[0].members.len(), 2560);
        assert_eq!(batch.groups[0].samples.len(), 8);
        assert_eq!(
            batch.groups[0].key.pattern,
            root.join("*").to_string_lossy()
        );
    });
}

#[test]
fn dense_file_batch_follows_symlinks() {
    file_batch(|policy, calls, root| {
        let target = root.with_extension("outside");
        std::fs::create_dir(&target).unwrap();
        let link = root.join("file-0000");
        std::fs::remove_file(&link).unwrap();
        std::os::unix::fs::symlink(target.join("missing"), link).unwrap();

        let batch = policy.batch_decide(policy.resolve_step(calls, root));
        assert_eq!(batch.groups.len(), 3);
        assert_eq!(batch.needs_approval[0].groups.len(), 2);
        assert_eq!(batch.groups[1].key.tool, "ExternalDir");
        assert_eq!(batch.groups[1].key.pattern, target.to_string_lossy());
        assert_eq!(batch.groups[1].members, [calls[0].call]);
        assert_eq!(batch.groups[2].members.len(), 2559);
        std::fs::remove_dir(target).unwrap();
    });
}

#[test]
#[ignore = "release-mode latency check"]
fn batch_2560_release_latency() {
    file_batch(|policy, calls, root| {
        let elapsed: Vec<_> = (0..7)
            .map(|_| {
                let start = Instant::now();
                let step = policy.resolve_step(black_box(calls), root);
                let resolution = start.elapsed();
                let batch = black_box(policy.batch_decide(step));
                let elapsed = start.elapsed();
                println!(
                    "  resolve {resolution:?}, decide {:?}",
                    elapsed - resolution
                );
                assert_eq!(batch.needs_approval.len(), 2560);
                assert_eq!(batch.groups.len(), 1);
                elapsed
            })
            .collect();
        println!("2,560 distinct paths, default rules: {elapsed:?}");
        let mut sorted = elapsed;
        sorted.sort_unstable();
        assert!(sorted[sorted.len() / 2] < std::time::Duration::from_millis(5));
    });
}

#[test]
fn workspace_symlink_loop_has_no_external_directory_check() {
    let root = std::env::temp_dir().join(format!("hya-batch-loop-{}", SessionId::new()));
    std::fs::create_dir(&root).unwrap();
    std::os::unix::fs::symlink("loop", root.join("loop")).unwrap();
    let snapshot = snapshot(
        PermissionRuleSpec {
            allow: vec!["Edit(loop)".into()],
            deny: vec![format!("ExternalDir({})", root.display())],
            ..PermissionRuleSpec::default()
        },
        &root,
    );
    assert!(snapshot.scope.contains(Path::new("loop")));
    let invocation = file("edit", Action::Edit, "loop");
    let call = entry("edit", crate::tool::ToolPermission::Tool, &invocation);
    let batch = snapshot.batch_decide(snapshot.resolve_step(std::slice::from_ref(&call), &root));
    assert_eq!(batch.allowed.len(), 1);
    assert!(batch.groups.is_empty());
    assert!(batch.denied.is_empty());
    std::fs::remove_dir_all(root).unwrap();
}

#[test]
fn patch_resolves_all_sources_and_move_destinations() {
    let temp = std::env::temp_dir().join(format!("hya-batch-patch-{}", SessionId::new()));
    let root = temp.join("repo");
    std::fs::create_dir_all(&root).unwrap();
    let root = root.canonicalize().unwrap();
    let outside = temp.canonicalize().unwrap().join("outside");
    let moved = outside.join("moved");
    let patch = format!(
        "*** Begin Patch\n*** Add File: one\n+data\n*** Update File: two\n*** Move to: {}\n*** Delete File: three\n*** End Patch",
        moved.display(),
    );
    for field in ["patchText", "patch"] {
        let input = serde_json::json!({field: patch});
        let invocation = Invocation::tool("apply_patch", Mode::Ask);
        let mut call = entry("apply_patch", crate::tool::ToolPermission::Tool, &invocation);
        call.input = Some(&input);
        let policy = snapshot(PermissionRuleSpec::default(), &root);
        let decision = policy.batch_decide(policy.resolve_step(std::slice::from_ref(&call), &root));
        assert_eq!(decision.needs_approval[0].groups.len(), 3);
        assert_eq!(
            decision.groups[0].samples,
            [
                (Action::Edit, Resource::Path("one".into())),
                (Action::Edit, Resource::Path("two".into())),
                (Action::Edit, Resource::Path("three".into())),
            ]
        );
        assert_eq!(decision.groups[0].members, [call.call]);
        assert_eq!(
            decision.groups[1].samples,
            [(
                Action::Edit,
                Resource::Path(moved.to_string_lossy().into_owned())
            )]
        );
        assert_eq!(decision.groups[2].key.pattern, outside.to_string_lossy());
    }
    std::fs::remove_dir_all(temp).unwrap();
}

#[tokio::test]
async fn batch_matches_serial_authorize_and_resource_assertions() {
    use crate::tool::permission::{Decision, PermissionInterceptor, RememberScope};
    use crate::tool::permission_batch::CallConsent;

    #[derive(Debug, Eq, PartialEq)]
    enum Trace {
        Hook(Action, Resource, Option<Decision>),
        Ask(Action, Resource, RememberScope, Decision),
    }
    struct Hook {
        response: Option<Decision>,
        trace: Arc<Mutex<Vec<Trace>>>,
    }
    impl PermissionInterceptor for Hook {
        fn intercept<'a>(
            &'a self,
            _: Option<SessionId>,
            action: Action,
            resource: &'a Resource,
        ) -> BoxFuture<'a, Option<Decision>> {
 Box::pin(async move {
            let response = if action == Action::Edit {
                self.response.clone()
            } else {
                None
            };
            self.trace.lock().unwrap().push(Trace::Hook(
                action,
                resource.clone(),
                response.clone(),
            ));
            response
        })
}
    }

    let temp = std::env::temp_dir().join(format!("hya-batch-serial-{}", SessionId::new()));
    let root = temp.join("repo");
    std::fs::create_dir_all(&root).unwrap();
    let outside = temp.canonicalize().unwrap().join("outside");
    let target = outside.join("file");
    let file_path = target.to_string_lossy();
    let invocation = file("edit", Action::Edit, &file_path);
    let call = entry("edit", crate::tool::ToolPermission::Tool, &invocation);
    let external = Resource::Path(outside.join("*").to_string_lossy().into_owned());

    for deny in [None, Some(Action::Edit), Some(Action::ExternalDirectory)] {
        for hook_reply in [
            None,
            Some(Decision::AllowOnce),
            Some(Decision::Reject {
                feedback: Some("hook rejected".into()),
            }),
        ] {
            for user_reply in [
                Decision::AllowOnce,
                Decision::Reject {
                    feedback: Some("user rejected".into()),
                },
            ] {
                let run = |batch: bool| {
                    let deny = deny.clone();
                    let hook_reply = hook_reply.clone();
                    let user_reply = user_reply.clone();
                    let external = external.clone();
                    let outside = &outside;
                    let root = &root;
                    let call = &call;
                    let invocation = &invocation;
                    let file_path = &file_path;
                    async move {
                        let snap = Arc::new(snapshot(
                            PermissionRuleSpec {
                                deny: match deny {
                                    Some(Action::Edit) => vec![format!("Edit({file_path})")],
                                    Some(Action::ExternalDirectory) => {
                                        vec![format!("ExternalDir({})", outside.display())]
                                    }
                                    _ => vec![],
                                },
                                ..PermissionRuleSpec::default()
                            },
                            root,
                        ));
                        let (plane, mut asks) = PermissionPlane::new(PermissionRules::default());
                        let trace = Arc::new(Mutex::new(Vec::new()));
                        let plane = plane
                            .with_permission_workdir(root.to_path_buf())
                            .with_policy_evaluator(snap.clone())
                            .with_interceptor(Arc::new(Hook {
                                response: hook_reply,
                                trace: trace.clone(),
                            }));
                        let current: PolicyView = Arc::new({
                            let plane = plane.clone();
                            move || (1, plane.clone())
                        });
                        let allow = async {
                            if batch {
                                let mut consent = CallConsent::default();
                                loop {
                                    let mut batch = snap.batch_decide(
                                        snap.resolve_step(std::slice::from_ref(call), root),
                                    );
                                    let mut approval =
                                        if let Some((_, _, approval)) = batch.denied.pop() {
                                            approval
                                        } else if let Some(pending) = batch.needs_approval.pop() {
                                            pending.approval
                                        } else {
                                            batch.allowed.pop().unwrap().1
                                        };
                                    if approval
                                        .authorize_next(
                                            plane.clone(),
                                            invocation,
                                            PermissionModel::Default,
                                            1,
                                            current.clone(),
                                            &mut consent,
                                            false,
                                        )
                                        .await?
                                        .is_some()
                                    {
                                        break Ok(());
                                    }
                                }
                            } else {
                                plane
                                    .authorize(invocation)
                                    .await?
                                    .assert(Action::ExternalDirectory, external)
                                    .await
                            }
                        };
                        let respond = async {
                            while let Some(ask) = asks.recv().await {
                                trace.lock().unwrap().push(Trace::Ask(
                                    ask.action,
                                    ask.resource,
                                    ask.remember,
                                    user_reply.clone(),
                                ));
                                ask.reply.send(user_reply.clone()).unwrap();
                            }
                        };
                        let result = tokio::select! {
                            result = allow => result,
                            () = respond => panic!("permission plane closed during authorization"),
                        };
                        let entries = std::mem::take(&mut *trace.lock().unwrap());
                        (result.err().map(|error| error.to_string()), entries)
                    }
                };
                let (serial, batch) =
                    tokio::time::timeout(std::time::Duration::from_secs(5), async {
                        tokio::join!(run(false), run(true))
                    })
                    .await
                    .unwrap();
                assert_eq!(serial, batch, "{deny:?}, {hook_reply:?}, {user_reply:?}");
            }
        }
    }
    std::fs::remove_dir_all(temp).unwrap();
}

#[tokio::test]
async fn default_unmatched_builtin_read_is_allowed_in_batch_and_serial() {
    let root = std::env::current_dir().unwrap();
    let invocation = file("read", Action::Read, "unmatched.txt");
    let call = entry("read", crate::tool::ToolPermission::ReadOnly, &invocation);
    let snapshot = Arc::new(snapshot(PermissionRuleSpec::default(), &root));
    let decision =
        snapshot.batch_decide(snapshot.resolve_step(std::slice::from_ref(&call), &root));
    assert!(decision.needs_approval.is_empty() && decision.allowed.len() == 1);

    let (plane, _asks) = PermissionPlane::new(PermissionRules::default());
    let plane = plane
        .with_permission_workdir(root)
        .with_policy_evaluator(snapshot);
    assert!(plane.authorize(&invocation).await.is_ok());
}

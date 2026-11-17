use super::*;
use crate::helper::parse_owner_json;

const OWNER: &str = "S-1-5-21-111-222-333-1001";
const EXE: &str = r"C:\Program Files\Drivecap\drivecap.exe";

fn ace(sid: &str, mask: u32) -> AceInfo {
    AceInfo {
        ace_type: 0,
        flags: 0,
        mask,
        sid: sid.into(),
    }
}

fn sd(owner: &str, protected: bool, aces: Vec<AceInfo>) -> SdInfo {
    SdInfo {
        owner: owner.into(),
        protected,
        aces,
    }
}

fn exec(command: &str, arguments: &str) -> ActionInfo {
    ActionInfo {
        is_exec: true,
        command: command.into(),
        arguments: arguments.into(),
        working_dir: String::new(),
    }
}

#[test]
fn task_xml_contains_owner_sid_and_system_principal() {
    let reg = task_registration(Path::new(EXE), OWNER).unwrap();
    assert!(reg.xml.contains("<UserId>S-1-5-18</UserId>"));
    assert!(reg.xml.contains("<RunLevel>HighestAvailable</RunLevel>"));
    assert!(reg.xml.contains(&format!("<Command>\"{EXE}\"</Command>")));
    assert!(reg.xml.contains("<Arguments>helper</Arguments>"));
    assert!(
        reg.xml
            .contains("<ExecutionTimeLimit>PT5M</ExecutionTimeLimit>")
    );
    assert!(
        reg.xml
            .contains("<MultipleInstancesPolicy>IgnoreNew</MultipleInstancesPolicy>")
    );
    assert!(reg.xml.contains("<Triggers />"));
    assert!(!reg.xml.contains("$(Arg"), "no Run(params) placeholder");
    assert_eq!(
        reg.task_sddl,
        format!("O:BAG:SYD:P(A;;FA;;;SY)(A;;FA;;;BA)(A;;GRGX;;;{OWNER})")
    );
    assert_eq!(
        reg.folder_sddl,
        format!("O:BAG:SYD:P(A;;FA;;;SY)(A;;FA;;;BA)(A;;GR;;;{OWNER})")
    );
}

#[test]
fn registration_refuses_a_non_sid_owner_and_odd_exe_paths() {
    for bad in ["", "S-1-5-21-1)(A;;FA;;;WD", "BU", "S-1-x"] {
        assert!(task_registration(Path::new(EXE), bad).is_err(), "{bad:?}");
    }
    for bad in [
        r"drivecap.exe",
        r#"C:\a" --once "C:\b\drivecap.exe"#,
        r"C:\$(Arg0)\drivecap.exe",
    ] {
        assert!(task_registration(Path::new(bad), OWNER).is_err(), "{bad:?}");
    }
}

#[test]
fn task_xml_escapes_the_exe_path() {
    let reg = task_registration(Path::new(r"C:\A&B <x>\drivecap.exe"), OWNER).unwrap();
    assert!(reg.xml.contains(r"C:\A&amp;B &lt;x&gt;\drivecap.exe"));
}

#[test]
fn stored_descriptor_as_set_is_accepted() {
    let task = sd(
        SID_ADMINS,
        true,
        vec![
            ace(SID_SYSTEM, 0x001F_01FF),
            ace(SID_ADMINS, 0x001F_01FF),
            ace(OWNER, 0x0012_00A9),
        ],
    );
    check_task_sd(&task, OWNER, TASK_ALLOWED_MASK).unwrap();
    let folder = sd(SID_SYSTEM, true, vec![ace(OWNER, 0x8000_0000)]);
    check_task_sd(&folder, OWNER, FOLDER_ALLOWED_MASK).unwrap();
}

#[test]
fn stored_descriptor_with_a_user_owner_inheritance_or_write_is_refused() {
    let owner_ace = || ace(OWNER, 0x0012_00A9);
    let cases = [
        sd(OWNER, true, vec![owner_ace()]),
        sd(SID_ADMINS, false, vec![owner_ace()]),
        sd(
            SID_ADMINS,
            true,
            vec![owner_ace(), ace("S-1-5-11", 0x0012_019F)],
        ),
        sd(SID_ADMINS, true, vec![ace(OWNER, 0x4000_0000)]),
        sd(SID_ADMINS, true, vec![ace(SID_SYSTEM, 0x001F_01FF)]),
        sd(
            SID_ADMINS,
            true,
            vec![
                owner_ace(),
                AceInfo {
                    ace_type: 5,
                    flags: 0,
                    mask: 0,
                    sid: String::new(),
                },
            ],
        ),
    ];
    for c in &cases {
        assert!(check_task_sd(c, OWNER, TASK_ALLOWED_MASK).is_err(), "{c:?}");
    }
    // Execute on the folder is more than it needs.
    let folder = sd(SID_ADMINS, true, vec![ace(OWNER, 0x2000_0000)]);
    assert!(check_task_sd(&folder, OWNER, FOLDER_ALLOWED_MASK).is_err());
}

#[test]
fn the_one_exec_action_running_helper_is_accepted() {
    let exe = Path::new(EXE);
    check_actions(&[exec(&format!("\"{EXE}\""), "helper")], exe).unwrap();
    check_actions(&[exec(&EXE.to_uppercase(), "helper")], exe).unwrap();
}

#[test]
fn other_actions_are_refused() {
    let exe = Path::new(EXE);
    let q = format!("\"{EXE}\"");
    let mut wd = exec(&q, "helper");
    wd.working_dir = "$(Arg0)".into();
    let mut not_exec = exec(&q, "helper");
    not_exec.is_exec = false;
    let cases: Vec<Vec<ActionInfo>> = vec![
        vec![],
        vec![exec(&q, "helper"), exec(&q, "helper")],
        vec![exec(&q, "helper $(Arg0)")],
        vec![exec(&q, "helper --once C:\\")],
        vec![exec(&q, "Helper")],
        vec![exec(r"C:\Users\me\drivecap.exe", "helper")],
        vec![wd],
        vec![not_exec],
    ];
    for c in &cases {
        assert!(check_actions(c, exe).is_err(), "{c:?}");
    }
}

#[test]
fn install_location_must_be_program_files_drivecap() {
    let pf = Path::new(r"C:\Program Files");
    check_install_location(Path::new(EXE), pf).unwrap();
    check_install_location(Path::new(r"c:\program files\DRIVECAP\Drivecap.exe"), pf).unwrap();
    for bad in [
        r"C:\Users\me\AppData\Local\Drivecap\drivecap.exe",
        r"C:\Program Files\Drivecap\sub\drivecap.exe",
        r"C:\Program Files\Drivecap-dev\drivecap.exe",
        r"C:\Program Files (x86)\Drivecap\drivecap.exe",
    ] {
        assert!(check_install_location(Path::new(bad), pf).is_err(), "{bad}");
    }
}

#[test]
fn location_chain_walks_exe_folder_and_every_ancestor() {
    let chain = location_chain(Path::new(EXE));
    let paths: Vec<_> = chain.iter().map(|(p, _)| p.display().to_string()).collect();
    assert_eq!(
        paths,
        [
            EXE,
            r"C:\Program Files\Drivecap",
            r"C:\Program Files",
            r"C:\"
        ]
    );
    assert!(std::ptr::eq(chain[0].1, &EXE_FILE_POLICY));
    assert!(std::ptr::eq(chain[1].1, &EXE_DIR_POLICY));
    assert!(
        chain[2..]
            .iter()
            .all(|(_, p)| std::ptr::eq(*p, &ANCESTOR_POLICY))
    );
}

#[test]
fn location_policies_match_the_dev_script() {
    use crate::helper_store::check_acl;
    let users = "S-1-5-32-545";
    // C:\ as shipped: Authenticated Users may add folders; inherit-only
    // CREATOR OWNER full control does not apply to C:\ itself.
    let root = [
        ace(SID_ADMINS, 0x001F_01FF),
        ace("S-1-5-11", 0x4),
        AceInfo {
            ace_type: 0,
            flags: 0x0B,
            mask: 0x1000_0000,
            sid: "S-1-3-0".into(),
        },
        ace(users, 0x0012_00A9),
    ];
    check_acl(SID_SYSTEM, &root, &ANCESTOR_POLICY).unwrap();
    let user_writable_dir = [ace(users, 0x2)];
    assert!(check_acl(SID_TRUSTED_INSTALLER, &user_writable_dir, &EXE_DIR_POLICY).is_err());
    let user_delete_child = [ace(users, DELETE_CHILD)];
    assert!(check_acl(SID_SYSTEM, &user_delete_child, &ANCESTOR_POLICY).is_err());
    let user_write_exe = [ace(users, 0x4)];
    assert!(check_acl(SID_SYSTEM, &user_write_exe, &EXE_FILE_POLICY).is_err());
    assert!(
        check_acl(OWNER, &[], &ANCESTOR_POLICY).is_err(),
        "user-owned folder"
    );
}

#[test]
fn owner_json_roundtrip() {
    let bytes = owner_json(OWNER, Some(r"C:\Users\me")).unwrap();
    let parsed = parse_owner_json(&bytes).unwrap();
    assert_eq!(parsed.sid, OWNER);
    assert_eq!(parsed.profile.as_deref(), Some(r"C:\Users\me"));
    let bytes = owner_json(OWNER, None).unwrap();
    assert_eq!(parse_owner_json(&bytes).unwrap().profile, None);
    assert!(owner_json("not-a-sid", None).is_err());
}

#[test]
fn only_a_user_account_sid_can_own_the_store() {
    for ok in [
        OWNER,
        "S-1-5-21-3623811015-3361044348-30300820-1013",
        "S-1-12-1-1234-5678-9012-3456",
    ] {
        assert!(check_owner_account(ok).is_ok(), "{ok}");
    }
    for bad in [
        "S-1-5-18",
        "S-1-5-19",
        "S-1-5-20",
        "S-1-5-32-544",
        "S-1-5-32-545",
        "S-1-1-0",
        "S-1-5-21-1-2-3",
        "S-1-5-21-1-2-3-4-5",
        "S-1-12-1-1-2-3",
        "S-1-5-80-1-2-3-4-5",
        "not a sid",
        "",
    ] {
        let e = check_owner_account(bad).unwrap_err();
        assert!(e.contains("interactively"), "{bad}: {e}");
    }
}

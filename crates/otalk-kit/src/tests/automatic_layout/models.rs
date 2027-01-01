//! The service gallery has no desktop grant. Its models must remain
//! inert. For editors use the real installed sources and their callbacks
//! so a newly added inspector or an invalid toolbar cannot go unnoticed.

use super::*;
use crate::controls::platform::{self, DocumentModels};
use otalk_package::{Layer, Package};

pub(super) const SERVICES: &str = r#"app Services {
    state status = ""
    view {
        WindowStyle(accent: #112233, menu_highlight: #334455, active_border: #667788, focus_ring: #99aabb)
        Panel {
            Text(status, name: "Native controls")
            FolderModel("list",true,change:s=>status=s) {
                FolderNavigator {
                    FolderBack(); FolderForward(); FolderUp(); FolderHome(); FolderLocation(editable:true)
                    FolderRefresh(); FolderQuickLook(); FolderInfo()
                }
                FolderItems(fixed:false)
                FolderStatus { FolderCount(selection:true); FolderFreeSpace() }
            }
            UsageModel(action:"",collector:true,change:s=>status=s) {
                UsagePath()
                UsageSplit { UsageRings(depth:4); UsageList(files:true) }
                UsageStatus(); UsageDetails(); UsageGuide(); UsageCollector(compact:true)
            }
            DisplayModel("1280x800",true,change:s=>status=s) {
                DisplayLogin {
                    RemoteBadge(); RemoteGuidance(); ComputerField(); AccountField(); RemotePassword()
                    ConnectionIssue(); ConnectButton()
                }
                RemoteScreen(view_only:true)
                DisplayBar { ConnectedComputer(); RemoteDimensions(); SecureAttention(); DisconnectButton() }
            }
            CaptureCaption()
            ActionBar { CopyScreenshot(); ScreenRecording(); TakeScreenshot(); SaveScreenshot() }
            RexHostTool("hosts"); RexSessionTool("sessions"); RexSetupTool("setup")
            RexSessionColor("",""); PaneHeaderAction("pane.close"); MinimizedPaneAction("restore_all")
            MonitorModel("Overview",["Overview","CPU"],change:s=>status=s) {
                MonitorNavigation(width:180, headings:false)
                ReadingGrid(columns:2) { ResourceTile("CPU",graph:true,legend:false,caption:true,navigate:false) }
                ResourceGraph(["CPU"],legend:true,height:100)
                ResourceValue("CPU")
                BusyProcesses(rows:5)
                ProcessTools { ProcessSearch(); ProcessFilters(); ProcessTree() }
                ProcessList(); ProcessStatus()
                ProcessActions { InspectProcess(); QuitProcess(); ForceQuitProcess() }
                ProcessorUse(); ProcessorCores(); ProcessorSpeeds(); IdleStates(); SystemLoad()
                MemoryUse(); CompressedSwap(); MemoryPressure(); MemoryCounters()
                DriveActivity(); VolumeSpace(); StoragePressure()
                NetworkLinks(); NetworkPrograms(); NetworkConnections()
                GraphicsLoad(); GraphicsReadings(power:true,memory:true,clock:true,temperature:false)
                GraphicsPrograms(); DisplayFrames(); FrameCapture()
                PointerReports(); TouchpadReports(); InputCounts()
                CommandSuggestions(); SuggestionLatency(); SuggestionTraining()
                BatteryLevel(); FanSpeeds(); SensorReadings(); ComputerInfo(); ResourcePressure()
                KernelSettings(); SupervisorStatus(); SupervisorFindings(); BackgroundJobs()
                GraphCollection(editable:false)
            }
        }
    }
}"#;

pub(super) fn documents(seen: &mut BTreeSet<String>) {
    for (app, choices) in [
        ("draw", "rectangle pen"),
        ("recorder", "tracks input mixer effects markers transcript library history"),
        ("tables", "values format data charts history sheet rules find pivot page"),
        ("compare", "files folders images merge overlay"),
        ("databases", "browse schema query"),
        ("fontbook", "specimen glyphs info"),
        ("paint", "brush wand clone"),
    ] {
        let package = Package::open(format!("../../data/otalk/apps/{app}")).unwrap();
        for proof in [false, true] {
            if proof && app != "fontbook" {
                continue;
            }
            let layers = if proof { vec![Layer::open("../../data/otalk/layers/font-proofs.otalk").unwrap()] } else { vec![] };
            let program = package.effective(&layers).unwrap().compile(&[]).unwrap();
            let host = Desktop::model_host(&program).unwrap();
            assert!(host.workspace().is_some(), "{app} lost its document window");
            let inspectors = DocumentModels::inspectors(&program);
            let mut vm = otalk_runtime::Runtime::new(Arc::new(program)).unwrap();
            vm.open().unwrap();
            vm.advance(0).unwrap();
            for choice in (if proof { "language-proof" } else { choices }).split_ascii_whitespace() {
                let view = vm.render(1180., 700.).unwrap();
                if proof {
                    let action = view.walk().find(|n| n.key == choice).unwrap();
                    vm.invoke(action.callbacks["press"], &[]).unwrap();
                } else {
                    let node = view.walk().find(|n| n.kind == "DocumentModel").unwrap();
                    vm.invoke(node.callbacks["change"], &[choice.into()]).unwrap();
                }
                for (w, h) in [(1180., 700.), (346., 220.)] {
                    let view = vm.render(w, h).unwrap();
                    let node = platform::slot(&view, host).unwrap_or_else(|| panic!("No visible {app} model after {choice} at {w} by {h}"));
                    let models = DocumentModels::read(&view, &inspectors).unwrap_or_else(|e| panic!("{app}, {choice} at {w} by {h} failed. {e}"));
                    assert_eq!(models.get(&node.key).unwrap().string("provider"), app);
                    observe(seen, &view);
                }
            }
        }
    }
}

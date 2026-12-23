// SPDX-License-Identifier: MPL-2.0
// Run on an isolated macOS runner after the packaged installer trial.
import AppKit

let home = URL(fileURLWithPath: ProcessInfo.processInfo.environment["TRIAL_HOME"]!)
let app = home.appendingPathComponent("Applications/Shara2e7.app")
let slides = home.appendingPathComponent("trial.pptx")
let workspace = NSWorkspace.shared
let executable = home.appendingPathComponent("Library/Application Support/HamzaLabs/Shara2e7/app/shara2e7")
let configuration = NSWorkspace.OpenConfiguration()
configuration.environment = ["HOME": home.path, "CFFIXED_USER_HOME": home.path]
configuration.createsNewApplicationInstance = true
func waitFor(_ predicate: () -> Bool) {
    let until = Date().addingTimeInterval(20)
    while !predicate() && Date() < until {
        RunLoop.current.run(until: Date().addingTimeInterval(0.2))
    }
    precondition(predicate(), "Launch Services did not open the installed app")
}
func launch(_ url: URL, file: Bool) {
    var started = false
    let completion: (NSRunningApplication?, Error?) -> Void = { instance, error in
        precondition(error == nil && instance != nil, "Launch Services refused the bundle")
        started = true
    }
    if file {
        workspace.open([slides], withApplicationAt: url, configuration: configuration, completionHandler: completion)
    } else {
        workspace.openApplication(at: url, configuration: configuration, completionHandler: completion)
    }
    waitFor { started }
}
func running() -> [NSRunningApplication] {
    workspace.runningApplications.filter { $0.executableURL?.path == executable.path }
}
launch(app, file: false)
waitFor { !running().isEmpty }
let ids = Set(running().map { $0.processIdentifier })
for item in running() {
    print("Running app name", item.localizedName ?? "(none)", "identifier", item.bundleIdentifier ?? "(none)", "activation", item.activationPolicy.rawValue)
}
launch(app, file: true)
waitFor {
    running().contains { instance in
        if ids.contains(instance.processIdentifier) { return false }
        let ps = Process()
        let pipe = Pipe()
        ps.executableURL = URL(fileURLWithPath: "/bin/ps")
        ps.arguments = ["-p", String(instance.processIdentifier), "-o", "command="]
        ps.standardOutput = pipe
        try! ps.run()
        ps.waitUntilExit()
        return String(decoding: pipe.fileHandleForReading.readDataToEndOfFile(), as: UTF8.self).contains(slides.path)
    }
}
print("Launch Services forwarded the presentation to the installed program")



// Manual dry runs can compare a throwaway exec-based launcher. Never ship it.
if let path = ProcessInfo.processInfo.environment["EXEC_TRIAL"] {
    let probe = URL(fileURLWithPath: path)
    let original = Set(workspace.runningApplications.map { $0.processIdentifier })
    launch(probe, file: false)
    RunLoop.current.run(until: Date().addingTimeInterval(5))
    let candidates = workspace.runningApplications.filter {
        !original.contains($0.processIdentifier) && ($0.executableURL == executable || $0.bundleIdentifier == "dev.hamzalabs.exec-trial")
    }
    for item in candidates {
        print("exec trial identity", item.localizedName ?? "(none)", item.bundleIdentifier ?? "(none)", item.activationPolicy.rawValue)
    }
    configuration.createsNewApplicationInstance = false
    let before = Set(workspace.runningApplications.map { $0.processIdentifier })
    launch(probe, file: true)
    RunLoop.current.run(until: Date().addingTimeInterval(3))
    print("exec trial later document created a new process", workspace.runningApplications.contains { !before.contains($0.processIdentifier) && $0.executableURL == executable })
}

// SPDX-License-Identifier: MPL-2.0
import AppKit

// Launch Services sends open-document events, not command-line arguments.
final class Launcher: NSObject, NSApplicationDelegate {
    var opened = false
    func launch(_ files: [String]) {
        guard let name = Bundle.main.object(forInfoDictionaryKey: "CFBundleName") as? String,
              ["Nosos", "Jadawel", "Shara2e7", "Rosoom", "Wathaeq"].contains(name) else { return }
        let binary = FileManager.default.homeDirectoryForCurrentUser
            .appendingPathComponent("Library/Application Support/HamzaLabs/\(name)/app/\(name.lowercased())")
        let child = Process()
        child.executableURL = binary
        child.arguments = files
        do { try child.run() }
        catch {
            let alert = NSAlert()
            alert.messageText = "Couldn’t open \(name). Run Maktab Setup again."
            alert.runModal()
        }
    }
    func application(_ sender: NSApplication, openFiles filenames: [String]) {
        opened = true
        for filename in filenames { launch([filename]) }
        sender.reply(toOpenOrPrint: .success)
    }
    func applicationDidFinishLaunching(_ notification: Notification) {
        if !opened { launch(Array(CommandLine.arguments.dropFirst())) }
        NSApp.terminate(nil)
    }
}
let delegate = Launcher()
let app = NSApplication.shared
app.delegate = delegate
app.run()

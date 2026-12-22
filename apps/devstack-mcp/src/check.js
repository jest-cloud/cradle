// Runs inside the bound Linux service. BusyBox timeout signals only npm, which
// can leave tests running. Keep the Docker exec alive for the entire group.
const { spawn } = require("node:child_process");
const fs = require("node:fs");
const child = spawn("npm", ["test"], { detached: true, stdio: "ignore" });

function signalGroup(signal) {
    try {
        process.kill(-child.pid, signal);
    } catch (error) {
        if (error.code !== "ESRCH") throw error;
    }
}

// The dev server (PID 1) may not reap orphaned zombies immediately.
function groupActive() {
    return fs.readdirSync("/proc").some(pid => {
        if (!/^\d+$/.test(pid)) return false;
        try {
            const stat = fs.readFileSync("/proc/" + pid + "/stat", "utf8");
            const [state, , group] = stat.slice(stat.lastIndexOf(")") + 2).split(" ");
            return Number(group) === child.pid && state !== "Z";
        } catch (error) {
            return error.code !== "ENOENT" && error.code !== "ESRCH";
        }
    });
}

let force;
const timer = setTimeout(() => {
    signalGroup("SIGTERM");
    force = setTimeout(() => signalGroup("SIGKILL"), 5000);
}, 110000);

child.on("error", () => process.exit(1));
child.on("exit", function finish(code) {
    if (groupActive()) return setTimeout(finish, 100, code);
    clearTimeout(timer);
    clearTimeout(force);
    process.exitCode = force ? 124 : (code ?? 1);
});

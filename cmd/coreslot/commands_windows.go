//go:build windows

package main

// Windows has no budget (PROTOCOL.md section 16): there is nothing to inspect, cancel, trim, stop or repair,
// and no run log to learn from, so these commands only answer a request for help (noBudget).

func statusCommand(args []string, io IO) int {
	fs, _, _, _ := statusFlags()
	return noBudget("status", statusUsage, fs, args, io)
}

func cancelCommand(args []string, io IO) int {
	fs, _ := cancelFlags()
	return noBudget("cancel", cancelUsage, fs, args, io)
}

func startCommand(args []string, io IO) int {
	fs, _, _ := startFlags()
	return noBudget("start", startUsage, fs, args, io)
}

func moveCommand(args []string, io IO) int {
	fs, _, _, _, _, _ := moveFlags()
	return noBudget("move", moveUsage, fs, args, io)
}

func quietCommand(args []string, io IO) int {
	fs, _ := quietFlags()
	return noBudget("quiet", quietUsage, fs, args, io)
}

func noStopCommand(args []string, io IO) int {
	fs, _ := noStopFlags()
	return noBudget("no-stop", noStopUsage, fs, args, io)
}

func trimCommand(args []string, io IO) int {
	fs, _, _ := trimFlags()
	return noBudget("trim", trimUsage, fs, args, io)
}

func stopCommand(args []string, io IO) int {
	return noBudget("stop", stopUsage, newFlagSet("coreslot stop"), args, io)
}

func watchCommand(args []string, io IO) int {
	fs, _ := watchFlags()
	return noBudget("watch", watchUsage, fs, args, io)
}

func doctorCommand(args []string, io IO) int {
	fs, _, _ := doctorFlags()
	return noBudget("doctor", doctorUsage, fs, args, io)
}

func statsCommand(args []string, io IO) int {
	fs, _, _ := statsFlags()
	return noBudget("stats", statsUsage, fs, args, io)
}

func reportCommand(args []string, io IO) int {
	fs, _, _ := reportFlags()
	return noBudget("report", reportUsage, fs, args, io)
}

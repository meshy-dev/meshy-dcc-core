-- Meshy DCC.app: the downloadable macOS app.
--
-- The app carries meshy-dcc and meshy-dcc-server in Contents/MacOS. Opening
-- it runs `meshy-dcc service install --app`, which copies them to
-- ~/.local/bin (unless the same or a newer version is there), starts the
-- background service from that copy and registers this app for meshy-dcc://
-- links; then it opens the Meshy DCC window. A link runs `meshy-dcc
-- handle-url`, setting up first if the app was never opened.
--
-- Commands write their errors to a file, not to the pipe `do shell script`
-- reads: a gateway they start must not keep this script waiting.

on run
	set appPath to my bundlePath()
	if not my setUp(appPath) then return
	my runCli(appPath, "ui", "")
end run

on open location theURL
	set appPath to my bundlePath()
	if not my isSetUp() then
		if not my setUp(appPath) then return
	end if
	my runCli(appPath, "handle-url", theURL)
end open location

on bundlePath()
	return POSIX path of (path to me)
end bundlePath

on bundledCli(appPath)
	return appPath & "Contents/MacOS/meshy-dcc"
end bundledCli

on isSetUp()
	try
		do shell script "test -x \"$HOME/.local/bin/meshy-dcc\" && test -f \"$HOME/Library/LaunchAgents/ai.meshy.dcc.gateway.plist\""
		return true
	on error
		return false
	end try
end isSetUp

-- Run one command and return true, or show its error and return false. The
-- alert shows the first line of the error without its code
-- ("error [INVALID_INPUT]: ...").
on runShell(command, failureTitle)
	set wrapped to "e=$(/usr/bin/mktemp -t meshy-dcc); " & command & " </dev/null >/dev/null 2>\"$e\"; s=$?; if [ $s -ne 0 ]; then /usr/bin/head -n 1 \"$e\" | /usr/bin/sed -E 's/^error \\[[A-Z_]+\\]: //' >&2; fi; /bin/rm -f \"$e\"; exit $s"
	try
		do shell script wrapped
		return true
	on error errMsg
		activate
		display alert failureTitle message errMsg as critical
		return false
	end try
end runShell

on setUp(appPath)
	set command to quoted form of my bundledCli(appPath) & " --output human service install --app " & quoted form of appPath
	return my runShell(command, "Meshy DCC could not finish setting up")
end setUp

-- Prefer the copy the service runs; the bundled one covers a missing copy.
on runCli(appPath, verb, argument)
	set command to "c=\"$HOME/.local/bin/meshy-dcc\"; [ -x \"$c\" ] || c=" & quoted form of my bundledCli(appPath) & "; \"$c\" --output human " & verb
	if argument is not "" then set command to command & " " & quoted form of argument
	return my runShell(command, "Meshy DCC")
end runCli

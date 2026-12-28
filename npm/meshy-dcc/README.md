# meshy-dcc

Turn your DCC instances into one creation pipeline, powered by Meshy and your
agent. Meshy DCC Core gives your agent one entry point to the 3D apps you have
open (Blender, Unity, Godot, Unreal Engine, Maya, 3ds Max, Houdini, Substance
3D Painter, ZBrush, Roblox Studio, FreeCAD, OpenSCAD and Material Maker): each
call goes to the exact instance, tools load as skills on demand, and every
change is read back.

Documentation and supported versions:
[docs.meshy.ai](https://docs.meshy.ai/en/webapp/plugins/meshy-dcc/introduction)

```sh
npm install -g meshy-dcc
meshy-dcc service install        # keeps Meshy DCC running and opens its links
meshy-dcc agent-skill            # shows where the agent Skill would go
meshy-dcc agent-skill --execute  # installs it for the agents on this computer
meshy-dcc ui                     # opens the Meshy DCC Core window
```

`service install` starts Meshy DCC in the background now and at each sign-in, so
the Meshy website can reach it. npm does not run it for you. Undo it with
`meshy-dcc service uninstall`.

Published for macOS on Apple Silicon, Windows x64, and Linux x64 with glibc 2.28
or newer. Upgrade with `npm install -g meshy-dcc@latest`; the agent Skill follows
the CLI version.

MIT licensed; see `LICENSE` and `NOTICE`.

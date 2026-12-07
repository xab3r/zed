---
title: Built-in Terminal - Zed
description: Zed's integrated terminal with multiple instances, custom shells, and deep editor integration.
---

# Terminal

Zed includes a built-in terminal emulator that supports multiple terminal instances, custom shells, and deep integration with the editor.

## Opening Terminals

| Action                  | macOS           | Linux/Windows   |
| ----------------------- | --------------- | --------------- |
| Toggle terminal panel   | `` Ctrl+` ``    | `` Ctrl+` ``    |
| Open new terminal       | `Ctrl+~`        | `Ctrl+~`        |
| Open terminal in center | Command palette | Command palette |

You can also open a terminal from the command palette with {#action terminal_panel::Toggle} or {#action workspace::NewTerminal}.

### Terminal Panel vs Center Terminal

Terminals can open in two locations:

- **Terminal Panel** — Docked at the bottom (default), left, or right of the workspace. Toggle with `` Ctrl+` ``.
- **Center Pane** — Opens as a regular tab alongside your files. Use {#action workspace::NewCenterTerminal} from the command palette.

## Working with Multiple Terminals

Create additional terminals with `Cmd+N` (macOS) or `Ctrl+N` (Linux/Windows) while focused in the terminal panel. Each terminal appears as a tab in the panel.

Split terminals horizontally with `Cmd+D` (macOS) or `Ctrl+Shift+5` (Linux/Windows).

## Configuring the Shell

By default, Zed uses your system's default shell (from `/etc/passwd` on Unix systems). To use a different shell:

```json [settings]
{
  "terminal": {
    "shell": {
      "program": "/bin/zsh"
    }
  }
}
```

To pass arguments to your shell:

```json [settings]
{
  "terminal": {
    "shell": {
      "with_arguments": {
        "program": "/bin/bash",
        "args": ["--login"]
      }
    }
  }
}
```

## Working Directory

Control where new terminals start:

| Value                                         | Behavior                                                                                                          |
| --------------------------------------------- | ----------------------------------------------------------------------------------------------------------------- |
| `"current_file_directory"`                    | Uses the current file's directory, falling back to the project directory, then the first project in the workspace |
| `"current_project_directory"`                 | Uses the current file's project directory (default)                                                               |
| `"first_project_directory"`                   | Uses the first project in your workspace                                                                          |
| `"always_home"`                               | Always starts in your home directory                                                                              |
| `{ "always": { "directory": "~/projects" } }` | Always starts in a specific directory                                                                             |

```json [settings]
{
  "terminal": {
    "working_directory": "first_project_directory"
  }
}
```

## Environment Variables

Add environment variables to all terminal sessions:

```json [settings]
{
  "terminal": {
    "env": {
      "EDITOR": "zed --wait",
      "MY_VAR": "value"
    }
  }
}
```

> **Tip:** Use `:` to separate multiple values in a single variable: `"PATH": "/custom/path:$PATH"`

### Python Virtual Environment Detection

Zed can automatically activate Python virtual environments when opening a terminal. By default, it searches for `.env`, `env`, `.venv`, and `venv` directories:

```json [settings]
{
  "terminal": {
    "detect_venv": {
      "on": {
        "directories": [".venv", "venv"],
        "activate_script": "default"
      }
    }
  }
}
```

The `activate_script` option supports `"default"`, `"csh"`, `"fish"`, and `"nushell"`.

To disable virtual environment detection:

```json [settings]
{
  "terminal": {
    "detect_venv": "off"
  }
}
```

## Fonts and Appearance

The terminal can use different fonts from the editor:

```json [settings]
{
  "terminal": {
    "font_family": "JetBrains Mono",
    "font_size": 14,
    "font_features": {
      "calt": false
    },
    "line_height": "comfortable"
  }
}
```

Line height options:

- `"comfortable"` — 1.618 ratio, good for reading (default)
- `"standard"` — 1.3 ratio, better for TUI applications with box-drawing characters
- `{ "custom": 1.5 }` — Custom ratio

### Cursor

Configure cursor appearance:

```json [settings]
{
  "terminal": {
    "cursor_shape": "bar",
    "blinking": "on"
  }
}
```

Cursor shapes: `"block"`, `"bar"`, `"underline"`, `"hollow"`

Blinking options: `"off"`, `"terminal_controlled"` (default), `"on"`

### Minimum Contrast

Zed adjusts terminal colors to maintain readability. The default value of `45` ensures text remains visible. Set to `0` to disable contrast adjustment and use exact theme colors:

```json [settings]
{
  "terminal": {
    "minimum_contrast": 0
  }
}
```

## Scrolling

Navigate terminal history with these keybindings:

| Action           | macOS                          | Linux/Windows    |
| ---------------- | ------------------------------ | ---------------- |
| Scroll page up   | `Shift+PageUp` or `Cmd+Up`     | `Shift+PageUp`   |
| Scroll page down | `Shift+PageDown` or `Cmd+Down` | `Shift+PageDown` |
| Scroll line up   | `Shift+Up`                     | `Shift+Up`       |
| Scroll line down | `Shift+Down`                   | `Shift+Down`     |
| Scroll to top    | `Shift+Home` or `Cmd+Home`     | `Shift+Home`     |
| Scroll to bottom | `Shift+End` or `Cmd+End`       | `Shift+End`      |

Adjust scroll speed with:

```json [settings]
{
  "terminal": {
    "scroll_multiplier": 3.0
  }
}
```

## Copy and Paste

| Action | macOS   | Linux/Windows  |
| ------ | ------- | -------------- |
| Copy   | `Cmd+C` | `Ctrl+Shift+C` |
| Paste  | `Cmd+V` | `Ctrl+Shift+V` |

### Copy on Select

Automatically copy selected text to the clipboard:

```json [settings]
{
  "terminal": {
    "copy_on_select": true
  }
}
```

### Keep Selection After Copy

By default, text stays selected after copying. To clear the selection:

```json [settings]
{
  "terminal": {
    "keep_selection_on_copy": false
  }
}
```

## Search

Search terminal content with `Cmd+F` (macOS) or `Ctrl+Shift+F` (Linux/Windows). This opens the same search bar used in the editor.

## Vi Mode

Toggle vi-style navigation in the terminal with `Ctrl+Shift+Space`. This allows you to navigate and select text using vi keybindings.

## Open Output in Editor

Two terminal context menu entries move text into a new editor buffer, where your normal keybindings and vi mode work:

- **Open Output in Editor** copies the whole terminal buffer, including scrollback.
- **Open Selection in Editor** copies just the selected text. It only appears when something is selected.

Neither action has a default keybinding. To add one:

```json [keymap]
{
  "context": "Terminal",
  "bindings": {
    "ctrl-shift-o": "terminal::OpenOutputInEditor"
  }
}
```

## Clear Terminal

Clear the terminal screen:

- macOS: `Cmd+K`
- Linux/Windows: `Ctrl+Shift+L`

## Option as Meta (macOS)

For Emacs users or applications that use Meta key combinations, enable Option as Meta:

```json [settings]
{
  "terminal": {
    "option_as_meta": true
  }
}
```

This reinterprets the Option key as Meta, allowing sequences like `Alt+X` to work correctly.

## Alternate Scroll Mode

When enabled, mouse scroll events are converted to arrow key presses in applications like `vim` or `less`:

```json [settings]
{
  "terminal": {
    "alternate_scroll": "on"
  }
}
```

## Path Hyperlinks

Zed detects file paths in terminal output and makes them clickable. `Cmd+Click` (macOS) or `Ctrl+Click` (Linux/Windows) opens the file in Zed, jumping to the line number if one is detected.

Common formats recognized:

- `src/main.rs:42` — Opens at line 42
- `src/main.rs:42:10` — Opens at line 42, column 10
- `File "script.py", line 10` — Python tracebacks

By default, `Cmd+Click`/`Ctrl+Click` opens links even when the running application has enabled mouse reporting (e.g. vim with `mouse=a`, htop). If you prefer those clicks to be forwarded to the application instead, disable `open_links_in_mouse_mode`; links can then still be opened with `Shift+Cmd+Click` (`Shift+Ctrl+Click`):

```json
{
  "terminal": {
    "open_links_in_mouse_mode": false
  }
}
```

## Panel Configuration

### Dock Position

```json [settings]
{
  "terminal": {
    "dock": "bottom"
  }
}
```

Options: `"bottom"` (default), `"left"`, `"right"`

### Default Size

```json [settings]
{
  "terminal": {
    "default_width": 640,
    "default_height": 320
  }
}
```

### Terminal Button

Hide the terminal button in the status bar:

```json [settings]
{
  "terminal": {
    "button": false
  }
}
```

### Toolbar

Show the terminal title in a breadcrumb toolbar:

```json [settings]
{
  "terminal": {
    "toolbar": {
      "breadcrumbs": true
    }
  }
}
```

The title can be set by your shell using the escape sequence `\e]2;Title\007`.

## Integration with Tasks

The terminal integrates with Zed's [task system](./tasks.md). When you run a task, it executes in the terminal. Rerun the last task from a terminal with:

- macOS: `Cmd+Alt+R`
- Linux/Windows: `Ctrl+Shift+R` or `Alt+T`

## AI Assistance

Select terminal output and run {#action agent::AddSelectionToThread} to ask about it in the [Agent Panel](./ai/agent-panel.md). Agents can also run terminal commands.

## Sending Text and Keystrokes

For advanced keybinding customization, you can send raw text or keystrokes to the terminal:

```json [keymap]
{
  "context": "Terminal",
  "bindings": {
    "alt-left": ["terminal::SendText", "\u001bb"],
    "ctrl-c": ["terminal::SendKeystroke", "ctrl-c"]
  }
}
```

## tmux Control Mode

Zed can show a tmux session with its own tabs and panes. The windows of the session become nested tabs in the terminal tab, and the panes become split terminals. This feature uses tmux control mode (`tmux -CC`) and needs tmux 3.8 or later.

The feature is off by default. Enable it in your settings:

```json [settings]
{
  "terminal": {
    "tmux_control_mode": true
  }
}
```

The setting applies to terminals that you open after the change. It is a user setting, so a project settings file cannot enable it.

Then start tmux in control mode in a terminal:

```sh
tmux -CC new -A -s main
```

You can also start it on a remote host:

```sh
ssh -t my-host tmux -CC new -A -s main
```

While the session is attached:

- The terminal tab shows the tmux icon and the name of the session.
- Each tmux window is a nested tab. Click a nested tab to select its window. The `+` button creates a window.
- In a tmux window with two or more panes, each pane has a header that looks like a tab. A window with one pane shows no pane header. Click a pane to select it.
- The close button of a nested tab closes the window, and the close button of a pane header closes the pane. tmux stops the programs in them and does not ask for confirmation. The `tabs.close_position` setting puts the close button at the left or the right side.
- Drag a nested tab to change the order of the windows.
- Drag a pane header to another pane to move or swap the pane. Drag it to a nested tab to move the pane to that window, or to the `+` button to move it to a new window.
- Drag the border between two panes to resize them.
- Search, copy, paste, and scrollback work in each pane as in other terminals. The search of the tab uses the active pane.
- When you close the terminal tab, Zed detaches from the session. The session continues on the tmux server.

### Active Pane Border

To show a border on the active pane, open the Settings Editor and search for `tmux_active_pane_border_width`. Set it to a width in pixels. The default is `0`, which shows no border.

Zed draws the border inside the area of the pane, below the pane header. This area includes the empty space that is too small for one more row or column of text, at the edges of the terminal tab and below a column that has fewer pane headers. The border does not change the number of rows and columns of the pane. As in tmux, a window that shows one pane has no border.

The theme color `terminal.tmux_active_pane_border_color` sets the color of the border. When a theme does not set this color, Zed uses the theme color `border.selected`. To change the color for one theme, use [`theme_overrides`](./themes.md#theme-overrides):

```json [settings]
{
  "terminal": {
    "tmux_active_pane_border_width": 2
  },
  "theme_overrides": {
    "One Dark": {
      "terminal.tmux_active_pane_border_color": "#e5c07bff"
    }
  }
}
```

### tmux Actions

In control mode, tmux does not read its key bindings, so the tmux prefix key has no function. Zed has an action for each common tmux command instead. The actions are in the command palette while a tmux pane has the focus. Zed defines no default keys for them.

| Action                                        | tmux command                       |
| --------------------------------------------- | ---------------------------------- |
| `tmux::NewWindow`                             | `new-window`                       |
| `tmux::SplitWindowHorizontally`               | `split-window -h`                  |
| `tmux::SplitWindowVertically`                 | `split-window -v`                  |
| `tmux::KillPane`                              | `kill-pane`                        |
| `tmux::KillWindow`                            | `kill-window`                      |
| `tmux::NextWindow`                            | `next-window`                      |
| `tmux::PreviousWindow`                        | `previous-window`                  |
| `tmux::LastWindow`                            | `last-window`                      |
| `tmux::SelectWindow`                          | `select-window`                    |
| `tmux::SelectPaneLeft`, `Right`, `Up`, `Down` | `select-pane -L`, `-R`, `-U`, `-D` |
| `tmux::SelectNextPane`                        | `select-pane -t :.+`               |
| `tmux::LastPane`                              | `last-pane`                        |
| `tmux::ResizePaneZoom`                        | `resize-pane -Z`                   |
| `tmux::ResizePaneLeft`, `Right`, `Up`, `Down` | `resize-pane -L`, `-R`, `-U`, `-D` |
| `tmux::SwapPaneUp`, `tmux::SwapPaneDown`      | `swap-pane -U`, `-D`               |
| `tmux::BreakPane`                             | `break-pane`                       |
| `tmux::NextLayout`                            | `next-layout`                      |
| `tmux::RotateWindow`                          | `rotate-window`                    |
| `tmux::RenameWindow`                          | `rename-window`                    |
| `tmux::RenameSession`                         | `rename-session`                   |
| `tmux::DetachClient`                          | `detach-client`                    |
| `tmux::CommandPrompt`                         | A command that you type            |
| `tmux::Resync`                                | `select-window`, `list-windows`    |
| `tmux::ForceQuit`                             | None. See below.                   |

`tmux::SplitWindowHorizontally` puts the new pane to the right of the active pane, as `split-window -h` does. `tmux::ForceQuit` leaves control mode in Zed without a command to tmux. Use it when the connection to tmux is broken and the terminal tab accepts no keys.

`tmux::Resync` reads the windows, the layouts, and the active panes from tmux again. Then it moves the focus to the active pane. Use it when the nested tabs or the panes do not agree with tmux. When a different client is attached to the same session, that client gets the window size when you type in it. This is the function of the tmux option `window-size latest`, which is the default. `tmux::Resync` also gives the current window the size of the terminal tab again.

To use the keys of tmux, add bindings in the `Terminal && Tmux` context to your keymap. This example repeats a part of the default tmux key table:

```json [keymap]
{
  "context": "Terminal && Tmux",
  "bindings": {
    "ctrl-b c": "tmux::NewWindow",
    "ctrl-b %": "tmux::SplitWindowHorizontally",
    "ctrl-b \"": "tmux::SplitWindowVertically",
    "ctrl-b x": "tmux::KillPane",
    "ctrl-b n": "tmux::NextWindow",
    "ctrl-b p": "tmux::PreviousWindow",
    "ctrl-b 1": ["tmux::SelectWindow", { "index": 1 }],
    "ctrl-b left": "tmux::SelectPaneLeft",
    "ctrl-b right": "tmux::SelectPaneRight",
    "ctrl-b z": "tmux::ResizePaneZoom",
    "ctrl-b d": "tmux::DetachClient",
    "ctrl-b :": "tmux::CommandPrompt",
    "ctrl-b ctrl-b": ["terminal::SendKeystroke", "ctrl-b"]
  }
}
```

With such a key sequence, Zed waits one second after `ctrl-b` for the second key. Then it sends `ctrl-b` to the program in the pane.

### Limitations

- tmux 3.8 or later is necessary. With an older version, Zed detaches from the session and shows a message.
- Windows is not supported.
- All windows of a tmux session have the same size. A pane header is higher than one terminal row, so a window can show empty areas when a different window has more rows of pane headers.
- Zed does not show floating panes and pane border status lines.
- The copy mode, the paste buffers, and the choosers of tmux are not available. Use the scrollback and the clipboard of Zed.
- A pane does not resolve relative paths for path hyperlinks, because Zed does not track the working directory of a tmux pane.
- After a restart of Zed, the terminal tab is a normal shell. Run the tmux command again to attach to the session.
- The pane commands of Zed, such as {#action pane::SplitRight}, act on the terminal tab and not on the tmux panes.

## All Terminal Settings

For the complete list of terminal settings, see the [Terminal section in All Settings](./reference/all-settings.md#terminal).

## What's Next

- [Tasks](./tasks.md) — Run commands and scripts from Zed
- [REPL](./repl.md) — Interactive code execution
- [CLI Reference](./reference/cli.md) — Command-line interface for opening files in Zed

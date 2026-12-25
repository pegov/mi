# Default Keybinds

### Prompt input

| Key | Action |
| --- | --- |
| `Enter` | Submit the prompt |
| `Shift+Enter` | Insert a newline |
| `Backspace` | Delete the previous character |
| `Ctrl+Y` | Copy the current prompt to the clipboard |
| `Ctrl+E` | Open the current prompt in `$EDITOR` |
| `Ctrl+Q` | Queue the prompt (empty prompt opens the queue menu) |
| `Ctrl+T` | Queue the prompt as a literal message, or steer the running response if one is in progress |
| `Esc` | Dismiss slash command suggestions |
| `Tab` | Complete the selected slash command |
| `Up` / `Down` | Select a slash command suggestion, or browse prompt history when no suggestions are shown |
| `Ctrl+P` / `Ctrl+N` | Same as `Up` / `Down` |
| `Ctrl+O` | Open the image menu |
| `Ctrl+C` | Exit the app from the prompt input, or interrupt the running response if one is in progress |

### Queue menu (`Ctrl+Q` with an empty prompt)

| Key | Action |
| --- | --- |
| `Enter` | Queue the typed message, or send queued prompts when the input is empty |
| `Backspace` | Delete the previous character of the queue input, or remove the last queued prompt when the input is empty |
| `Esc` / `Ctrl+Q` | Close the queue menu and discard the queue input |
| `Ctrl+C` | Close the queue menu, pause the queue, and interrupt the running turn |

### Image menu (`Ctrl+O`)

| Key | Action |
| --- | --- |
| `n` | Start a new image from a pasted value |
| `Enter` | Add the pasted base64 image or data URL |
| `Backspace` | Delete the previous character of the paste input, or remove the last added image when not pasting |
| `Esc` | Leave paste input, or close the image menu |

`Ctrl+C` exits the app.

### During a response

| Key | Action |
| --- | --- |
| `Ctrl+C` | Interrupt the running response and pause queued prompts |
| `Ctrl+Q` | Queue the typed prompt for the next turn, or open the queue menu when the prompt is empty |
| `Ctrl+T` | Steer the running response with the typed prompt |
| `Ctrl+U` | Toggle separate tool calls (`/unmt`) |

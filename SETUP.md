# Setting up tuiview

Two Macs are involved: the **viewing Mac**, where tuiview runs in a terminal pane, and
the **Mac being viewed**. Each step below says what to do, then how to check it worked.

Steps marked **(person)** need someone to type a password or click in a macOS dialog.
Everything else can be run as written, by you or by a coding agent working for you.
An agent should stop at a **(person)** step, say what is needed, and carry on once it
is done. It should never type the Mac's password itself, nor click a permission
dialog on anyone's behalf.

## What you need

* A viewing Mac with a terminal that draws Kitty graphics: Rex, Ghostty, kitty or
  WezTerm. Not macOS Terminal, and not inside tmux.
* Rust 1.88 or newer (`rustup`, from https://rustup.rs).
* A Mac to view, with Screen Sharing. Tailscale on both is the easy way for them to
  reach each other; without it, see [Without Tailscale](#without-tailscale).
* For the faster picture (part 2): the Mac being viewed on Apple silicon with macOS
  14 or later, and SSH to it from the viewing Mac.

## Part 1: tuiview

### 1. Install it, on the viewing Mac

```sh
git clone <this repository> ~/dev/tuiview
cd ~/dev/tuiview
cargo install --path . --locked
```

Check: `tuiview --print-caps`, run in the terminal you will use, says
`kitty graphics       yes`.

### 2. Turn on Screen Sharing, on the Mac being viewed (person)

System Settings > General > Sharing > **Screen Sharing** on, and the account you will
log in as allowed under its (i) button.

Check, from the viewing Mac: `nc -z -G 3 NAME 5900 && echo open`, where NAME is the
Mac's tailnet name or address.

### 3. Connect once (person)

```sh
tuiview          # pick the Mac from your tailnet's list
tuiview NAME     # or name it
```

The first time, tuiview shows the Mac's key fingerprint to confirm, asks for the
account's password, and offers to keep it in the login keychain. Saying yes means
later connections, including ones an agent starts, need no password.

Check: the Mac's screen appears in the pane. `tuiview NAME` now works without asking.

## Part 2: the faster picture (optional)

`tuiview-agent` is a small app on the Mac being viewed that sends its screen as
hardware video over SSH: about 60 frames a second where Screen Sharing manages 3 to
30. tuiview uses it automatically once it is installed, and Screen Sharing's picture
whenever it is not.

### 4. Turn on SSH, on the Mac being viewed (person)

System Settings > General > Sharing > **Remote Login** on, for the same account.

Then, from the viewing Mac, let it log in with a key:

```sh
ssh-copy-id ACCOUNT@NAME     # asks for the password once (person)
ssh ACCOUNT@NAME true        # accept the host key the first time (person)
```

Check: `ssh -o BatchMode=yes ACCOUNT@NAME true && echo ok` prints `ok` without
asking anything.

### 5. Make a signing identity, on the viewing Mac

macOS gives Screen Recording to whatever signed the app, so every build has to be
signed by the same identity to keep the permission. A self-signed one is enough:

```sh
xcode-select --install       # if `swiftc --version` fails; installing is a click (person)
agent/signing-identity.sh    # does nothing if the identity is already there
```

Check: `security find-certificate -c "tuiview agent signing"` finds it.

The first build may ask whether codesign can use the key (person): choose **Always
Allow**.

### 6. Install the agent on the Mac being viewed

```sh
agent/install.sh ACCOUNT@NAME
```

It builds the agent, copies it to `~/Applications` there, checks its signature, and
reports its permission. On a first install it ends with "Screen Recording is not
granted yet" (exit code 3) and opens the request on that Mac.

### 7. Allow Screen Recording, on the Mac being viewed (person)

On that Mac's screen, or through `tuiview NAME`, allow **tuiview-agent** in the dialog,
or under System Settings > Privacy & Security > Screen & System Audio Recording. Then:

```sh
agent/install.sh ACCOUNT@NAME   # again, to check: ends with "ready"
```

### 8. Check it is in use

```sh
tuiview NAME
```

The log says so: `grep "pictures now come from tuiview-agent" ~/Library/Logs/tuiview/NAME.log`.
Without a terminal: `tuiview --agent ACCOUNT@NAME --bench 5` prints the frame rate.

tuiview reaches the agent as `ACCOUNT@NAME`, the account Screen Sharing logs in as at
the name you gave tuiview. If SSH needs another destination, give it with
`tuiview NAME --agent DESTINATION`. `--no-agent` leaves the agent out.

## Part 3: the Mac's shortcuts, in Rex (optional)

Rex keeps some keys for itself (Cmd+C copies, Cmd+A selects all) and rewrites others
for shells (Option+Left becomes Option+B), so tuiview never sees them.
`rex/tuiview-keys.lua` makes Rex pass them to tuiview, as pressed, when the focused
pane is running tuiview, and leaves every other pane as it was. Other terminals don't
need this.

### 9. Load it from Rex's config, on the viewing Mac

Add this to `~/.config/rex/init.lua` (make the file if there is none), with the path
to your clone, then reload:

```lua
-- >>> tuiview keys >>>
do
  local path = os.getenv("HOME") .. "/dev/tuiview/rex/tuiview-keys.lua"
  local chunk, err = loadfile(path)
  if chunk then chunk() else rex.log("warn", "tuiview keys: " .. tostring(err)) end
end
-- <<< tuiview keys <<<
```

```sh
rex config reload
```

Check: `rex keymap | grep tuiview_copy` shows Cmd+C bound to it. In a tuiview pane,
Cmd+A selects everything on the Mac and Option+Left jumps back a word; in any other
pane they do what they did before.

If the file binds `cmd+c` itself (Ghostty's migrated `rex.bind("cmd+c", "pane.copy")`
does), put this block after it, or remove that line: the later binding wins.

To add a key, add a line to `keys` in `rex/tuiview-keys.lua` and reload. To remove
all of it, delete the block from `init.lua` and reload.

## Updating

```sh
cd ~/dev/tuiview && git pull
cargo install --path . --locked
agent/install.sh ACCOUNT@NAME     # only when agent/ changed; the permission is kept
```

The permission survives updates as long as the same signing identity signs them. A
build signed by a different identity, such as one made on another Mac, has to be
allowed again (step 7).

## Removing it

On the viewing Mac:

```sh
cargo uninstall tuiview
# and the tuiview keys block in ~/.config/rex/init.lua, if you added it (part 3)
rm -rf ~/.config/tuiview ~/Library/Logs/tuiview
security delete-generic-password -s tuiview          # the saved password, if any
security delete-certificate -c "tuiview agent signing"   # the signing identity
```

On the Mac being viewed:

```sh
rm -rf ~/Applications/tuiview-agent.app
tccutil reset ScreenCapture dev.tuiview.agent
```

Then turn off Remote Login and Screen Sharing there if nothing else uses them.

## Without Tailscale

tuiview connects only to the tailnet's devices unless told otherwise: Tailscale is
what encrypts the link end to end and proves which machine is at the other end. On a
network you trust:

```sh
tuiview ACCOUNT@mac.local --any-network
```

## When something is wrong

| What you see | What to do |
|---|---|
| "this terminal did not answer the Kitty graphics query" | Use Rex, Ghostty, kitty or WezTerm, outside tmux. |
| The account is refused although the password is right | Allow the account under Screen Sharing's (i) on that Mac (step 2). |
| Only the lock screen shows | Someone has to unlock that Mac once, through tuiview or at it. |
| Fewer than 30 frames a second on a moving screen | The agent is not in use: check its log line (step 8), then step 4's check and `agent/install.sh`. |
| `agent/install.sh` says it cannot reach the Mac | Step 4's check fails: fix SSH first. |
| A permission dialog for "sshd-keygen-wrapper" on that Mac | Something ran a script over SSH that needed one. Choose Don't Allow; tuiview never needs it. |

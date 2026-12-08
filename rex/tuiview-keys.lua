-- tuiview keys for Rex: in a pane running tuiview, the Mac's shortcuts go to the Mac.
--
-- Rex keeps some keys for itself (Cmd+C copies, Cmd+A selects all) and rewrites others
-- for shells (Option+Left becomes Option+B), so a program in a pane never sees them.
-- This file makes Rex hand them to tuiview, as pressed, when the focused pane's program
-- is tuiview, and leaves them as they were everywhere else. Load it from
-- ~/.config/rex/init.lua (see SETUP.md, part 3), then run `rex config reload`.
--
-- Keys passed to the Mac: Cmd+A, X, Z, Shift+Cmd+Z, F, S and C; Option with the arrows,
-- with or without Shift; Cmd with the arrows, without Shift (Shift+Cmd+arrows stay Rex's,
-- since they opened a side menu in other panes); Option/Cmd+Backspace and Option+Delete. Cmd+V stays
-- Rex's paste: tuiview puts the pasted text on the Mac's clipboard and presses Cmd+V
-- there itself. Add a key by adding a line to `keys` below.

do
  local terminal = "com.superlogical.terminal"

  local function in_tuiview(ctx)
    if not ctx.block_id then return false end
    local p = rex.block.call(terminal, "process", { block_id = ctx.block_id })
    return p ~= nil and p.foreground ~= nil and p.foreground.name == "tuiview"
  end

  -- A key as tuiview asked Rex to report keys (the Kitty keyboard protocol): a press
  -- and a release. `mods` is 1 plus shift 1, option 2, control 4, command 8.
  local function send(ctx, code, final, mods)
    local data = string.format("\27[%d;%d%s\27[%d;%d:3%s", code, mods, final, code, mods, final)
    rex.block.call(terminal, "write", { block_id = ctx.block_id, data = data })
  end

  local CMD, OPT, SHIFT = 8, 2, 1
  local keys = {}
  local function letter(key, ch, mods) keys[#keys + 1] = { key, string.byte(ch), "u", 1 + mods } end
  local function arrow(key, final, mods) keys[#keys + 1] = { key, 1, final, 1 + mods } end

  for _, ch in ipairs({ "a", "x", "z", "f", "s" }) do letter("cmd+" .. ch, ch, CMD) end
  letter("shift+cmd+z", "z", CMD + SHIFT)
  for name, final in pairs({ left = "D", right = "C", up = "A", down = "B" }) do
    arrow("alt+" .. name, final, OPT)
    arrow("shift+alt+" .. name, final, OPT + SHIFT)
    arrow("cmd+" .. name, final, CMD)
  end
  keys[#keys + 1] = { "alt+backspace", 127, "u", 1 + OPT }
  keys[#keys + 1] = { "cmd+backspace", 127, "u", 1 + CMD }
  keys[#keys + 1] = { "alt+delete", 3, "~", 1 + OPT }

  for _, k in ipairs(keys) do
    rex.bind(k[1], function(ctx)
      if not in_tuiview(ctx) then return false end
      send(ctx, k[2], k[3], k[4])
      return true
    end)
  end

  -- Copy needs an action, because only an action can fall back to Rex's own copy.
  rex.action{
    name = "tuiview_copy",
    title = "Copy (to the Mac in a tuiview pane)",
    run = function(ctx)
      if in_tuiview(ctx) then
        send(ctx, string.byte("c"), "u", 1 + CMD)
      else
        rex.client.queue("pane.copy")
      end
    end,
  }
  rex.bind("cmd+c", "tuiview_copy")
end

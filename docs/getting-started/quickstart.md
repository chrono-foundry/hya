# 5-Minute Quickstart

Fix a $10 shipping mistake with Hya in a practice shop. No coding experience needed.

<div class="qs-receipt">
<div class="qs-order"><svg viewBox="0 0 60 60" width="54" height="54" fill="none" stroke="currentColor" stroke-width="2" stroke-linejoin="round" aria-hidden="true"><path fill="#73c8e8" fill-opacity=".22" d="M6 16 30 4 54 16 54 43 30 56 6 43Z"/><path d="M6 16 30 29 54 16M30 29V56M18 10 42 22V34L48 31V19L24 7M12 35l10 5"/></svg><div><small>Practice order</small><b>$100.00</b><span>Free shipping from $100</span></div></div>
<div><small>Before the fix</small><b>$10 shipping</b><span>4 of 5 checks pass</span></div>
<span class="qs-arrow" aria-hidden="true">→</span>
<div><small>Goal</small><b>$0 shipping</b><span>5 of 5 checks pass</span></div>
</div>

<div class="qs-route">

[<span>Install Hya</span> <small>~1 min</small>](#1-install-hya) [<span>Connect a model</span> <small>~1.5 min</small>](#2-connect-a-model) [<span>Open the shop</span> <small>~0.5 min</small>](#3-open-the-practice-shop) [<span>Fix the bug</span> <small>~2 min</small>](#4-fix-the-bug)

</div>

Five minutes assumes your account or API key is ready. Downloads can take longer and your provider may charge for use. [Already connected? Open the practice shop.](#3-open-the-practice-shop)

## 1. Install Hya

<div class="docs-tabs qs-platform" data-label="Open your system terminal">
<div id="qs-mac" data-tab="macOS">

On an Apple silicon Mac, press <kbd>⌘ Space</kbd> → type **Terminal** → press <kbd>Enter</kbd>. Paste the command below with <kbd>⌘ V</kbd> and press <kbd>Enter</kbd>.

</div>
<div id="qs-linux" data-tab="Linux">

Open **Applications** → search for **Terminal** → press <kbd>Enter</kbd>. Paste the command below with <kbd>Ctrl Shift V</kbd> and press <kbd>Enter</kbd>.

</div>
<div id="qs-windows" data-tab="Windows (WSL 2)">

Open **Start** → **Ubuntu** or **Debian** in WSL 2. In Windows Terminal, paste with <kbd>Ctrl Shift V</kbd> and press <kbd>Enter</kbd>. If you only see PowerShell, [set up WSL 2 first](installation.md#install-on-windows-wsl-2).

</div>
</div>

```sh title="System terminal · Install Hya"
curl -fsSL https://get.hyagent.ai/install.sh | sh
```

Wait for the installer to finish. In the **same window**, paste both lines to make Hya available here and check its version.

```sh title="System terminal · Check version"
export PATH="$HOME/.local/bin:$PATH"
hya --version
```

**Look for a version number.** Yours may differ from the one below. Select any screenshot to enlarge it.

[![Installation check in the terminal. Running hya --version returned hya 0.68.7.](../assets/quickstart/version.png)](../assets/quickstart/version.png)

<details>
<summary>Installation failed or “command not found”?</summary>

Check the [system requirements](installation.md#prepare-your-terminal) for your computer. If the version check fails, try `"$HOME/.local/bin/hya" --version`. If that works, [add Hya to your PATH](installation.md#make-hya-available-on-path). For missing components, see [installation troubleshooting](installation.md#troubleshooting).

</details>

<a id="2-check-your-active-model"></a>

## 2. Connect a model

Choose how to access the AI that will fix the shop. You don’t need a Hya account.

<div class="docs-tabs" data-label="Model access">
<div id="quick-login" data-tab="Sign in">

Run this in the **system terminal** you used for installation.

```sh title="System terminal · Sign in"
hya auth login
```

[![Sign-in menu with numbered providers. The last line asks for a number or name.](../assets/quickstart/login.png)](../assets/quickstart/login.png)

Enter your provider’s number or name. In this example, **1** starts ChatGPT sign-in. Follow the prompts, then return to this terminal.

</div>
<div id="quick-key" data-tab="API key">

Keep your key handy. Open Hya below, then use `/key` to enter it in the dedicated field. Never paste it into a chat message.

</div>
<div id="quick-connected" data-tab="Already connected">

Skip the rest of this step. If Hya is open, send `/exit` in its message box. Once the terminal prompt returns, [open the practice shop](#3-open-the-practice-shop).

</div>
</div>

### Open Hya

Type this in your **system terminal** and press **Enter**. If asked about folder trust, choose **Limited** for this setup.

```sh title="System terminal · Open Hya"
hya
```

You’re now inside **Hya** in the same window. Use the outlined **message box near the bottom** for commands beginning with `/`.

<details id="enter-your-key">
<summary>Using an API key? Set it in Hya before choosing a model</summary>

In Hya’s message box, type `/key` and press **Enter**.

[![The Providers screen. The bottom row shows a to add a provider and k to set a key.](../assets/connect/providers.png)](../assets/connect/providers.png)

Select your provider and press **k**. If it’s missing, press **a** and enter its name, protocol and base URL using the [provider guide](connect-a-model.md#api-key).

[![A masked sample key in the dedicated API key field.](../assets/connect/key.png)](../assets/connect/key.png)

Check the destination and paste your key **only into the API key field**, never into chat. Press **Enter** to save. Press **Esc** to return to chat if the provider list is still open.

</details>

### Choose your model

<div class="qs-input">
<small>Example · Inside Hya</small>
<div><span>/model</span><span>← Type here, then press Enter</span></div>
<div><span>offline</span><span>← Your current model</span></div>
</div>

Type `/model` and press **Enter**. Use **↑ ↓** to highlight a model that can edit files and run commands, then press **Enter**. Remember its name for the practice shop.

[![Hya model picker with GPT-5.6-Luna selected. The bottom row shows arrow keys to select and Enter to choose.](../assets/quickstart/modelpick.png)](../assets/quickstart/modelpick.png)

**Seeing `offline` or getting your own words back?** The offline model only echoes messages. It can’t fix the shop. Use `/model` to switch and check that your model’s name appears at the bottom.

<details>
<summary>My model is missing or sign-in failed</summary>

In `/key`, check the provider and press **r** to refresh its models, then try `/model` again. See [connection troubleshooting](connect-a-model.md#troubleshooting) or [local models](connect-a-model.md#local-model).

</details>

### Return to the terminal

Once your model’s name appears at the bottom, send this in **Hya’s message box**.

```text title="Hya message box · Return to terminal"
/exit
```

<div class="qs-switch">

**Keep this window open.** Wait for the outlined message box to disappear. When you see the terminal prompt again (often ending in `$` or `%`), you’re ready for Step 3. You can ignore the resume command.

</div>

<a id="1-open-hya-in-a-project"></a>
<a id="open-the-practice-shop"></a>

## 3. Open the practice shop

The setup script creates a fresh practice folder with three files. You don’t need to create or download them yourself.

<div class="qs-files">
<div><svg viewBox="0 0 24 24" width="22" height="22" fill="none" stroke="currentColor" stroke-width="1.7" stroke-linecap="round" stroke-linejoin="round" aria-hidden="true"><path d="M4 5h6l2 2 2-2h6v14h-6l-2 2-2-2H4zM12 7v14"/></svg><b>README.md</b><small>Shop rules</small><p>Orders of $100 or more ship free. All others cost $10 to ship.</p></div>
<div><svg viewBox="0 0 24 24" width="22" height="22" fill="none" stroke="currentColor" stroke-width="1.7" stroke-linecap="round" stroke-linejoin="round" aria-hidden="true"><path d="M8 6l-6 6 6 6m8-12 6 6-6 6M14 3l-4 18"/></svg><b>shipping.sh</b><small>File to fix</small><p>Calculates the shipping fee. This is the only file Hya should change.</p></div>
<div><svg viewBox="0 0 24 24" width="22" height="22" fill="none" stroke="currentColor" stroke-width="1.7" stroke-linecap="round" stroke-linejoin="round" aria-hidden="true"><path d="M4 6l2 2 4-5M4 15l2 2 4-5M13 6h7m-7 9h7"/></svg><b>test.sh</b><small>Five checks</small><p>Compares the fee for five orders with the rules. Leave these checks unchanged.</p></div>
</div>

Select **Copy setup script**, paste it into your **system terminal** and press **Enter**. If you still see Hya’s message box, [return to the terminal](#return-to-the-terminal) first.

<div class="qs-setup">

**System terminal** · Create the example and open Hya

</div>

<details id="qs-source">
<summary>Review the setup script and the three files it creates</summary>

```sh title="System terminal · Practice shop"
demo_dir=$(mktemp -d "$HOME/hya-shipping.XXXXXX") &&
cd "$demo_dir" && (
    set -e
    printf 'Demo folder: %s\n' "${PWD##*/}"
    cat > README.md <<'README'
Orders of $100 or more ship free. All other orders cost $10 to ship.
Inputs are whole, non-negative dollar amounts.
Run sh test.sh to verify. Only edit shipping.sh.
README

    cat > shipping.sh <<'SHIPPING'
shipping_fee() {
    if [ "$1" -gt 100 ]; then
        echo 0
    else
        echo 10
    fi
}
SHIPPING

    cat > test.sh <<'TEST'
#!/bin/sh
set -eu
. ./shipping.sh
passed=0
check() {
    actual=$(shipping_fee "$1")
    if [ "$actual" = "$2" ]; then
        passed=$((passed + 1))
        printf 'PASS order=$%s\n' "$1"
    else
        printf 'FAIL order=$%s expected=$%s actual=$%s\n' "$1" "$2" "$actual"
    fi
}
check 50 10
check 99 10
check 100 0
check 101 0
check 200 0
printf '%s/5 passed\n' "$passed"
[ "$passed" -eq 5 ]
TEST

    result=$(sh test.sh) && status=0 || status=$?
    printf '%s\n' "$result"
    [ "$status" -eq 1 ]
    printf '%s\n' "$result" | grep -Fxq 'FAIL order=$100 expected=$0 actual=$10'
    printf '%s\n' "$result" | grep -Fxq '4/5 passed'
    hya
)
```

</details>

<details>
<summary>Hya asks whether to trust this folder</summary>

Check that the folder matches the one the script just created. Choose **Limited** and press **Enter**. The shop doesn’t need project extensions.

[![Project Trust prompt with Limited selected above Trust All and Do not trust.](../assets/quickstart/trust.png)](../assets/quickstart/trust.png)

</details>

The script checks five orders, then opens **Hya** in the practice folder. You’re back in the **message box**. If you see `offline` or a different model, use `/model` to select the one you chose in Step 2.

### Reproduce the mistake

Send this in **Hya’s message box**, including the **!**, to see the five results again. If asked, approve only the [test command](#qs-run).

```text title="Hya message box · Before the fix"
!sh test.sh
```

Look for **4/5 passed**. The `FAIL` line shows the shop charged $10 for a $100 order that should ship free. If you see a different result, [open a fresh shop](#3-open-the-practice-shop) in a new terminal.

[![Four of five tests pass. The $100 order fails with expected $0 and actual $10.](../assets/quickstart/before.png)](../assets/quickstart/before.png)

<a id="3-read-and-edit-files-with-file"></a>
<a id="3-fix-the-bug"></a>

## 4. Fix the bug

### Ask Hya to fix it

Paste this request into **Hya’s message box** and press **Enter**. The `@` names point to the practice files.

```text title="Hya message box · Send this request"
A $100 order should ship free, but the shop charges $10.
Read @README.md and @test.sh. Fix only @shipping.sh with the file editor.
Leave the tests unchanged. Run sh test.sh and explain the fix in one sentence.
```

<a id="4-approve-permission-prompts"></a>

**If Hya asks for permission**, match the action to one of the examples below. Choose **Allow for this step** or **Allow once** only if it matches. Deny unexpected requests.

<div class="docs-tabs" data-label="Permission examples">
<div id="qs-edit" data-tab="Edit the file">

Check that the only file being changed is `shipping.sh`.

[![The edit prompt lists shipping.sh and highlights Allow for this step.](../assets/quickstart/allow.png)](../assets/quickstart/allow.png)

</div>
<div id="qs-run" data-tab="Run the tests">

Check that the command is `sh test.sh`. It runs the same five checks.

[![The command prompt lists sh test.sh and highlights Allow for this step.](../assets/quickstart/approve.png)](../assets/quickstart/approve.png)

</div>
</div>

<details>
<summary>The same edit keeps failing or asking for approval</summary>

If you see `unknown field` after approving the edit, press **Esc** to stop the retry. Send this follow-up in Hya and review the new request before approving it.

[![The editor rejected the old field and expected path or edits.](../assets/quickstart/retry.png)](../assets/quickstart/retry.png)

```text title="Hya message box · Retry the edit"
Please retry with the write tool to save only shipping.sh.
Do not use edit or shell to change files. Leave the tests alone.
Run sh test.sh and explain the fix.
```

</details>

### Check the result yourself

When Hya finishes, run the checks again yourself in the same message box.

```text title="Hya message box · After the fix"
!sh test.sh
```

<div class="qs-shots qs-comparison">

**Before · 4/5 passed**
[![Before the fix, only the $100 order failed.](../assets/quickstart/before.png)](../assets/quickstart/before.png)

**After · 5/5 passed**
[![After the fix, the $100 order passes along with the other four orders.](../assets/quickstart/after.png)](../assets/quickstart/after.png)

</div>

**Did your run show 5/5 passed with the original tests?** If so, you fixed the shop. The $100 order ships free and the other four orders still have the correct fee.

<details>
<summary>See the model’s explanation and the independent test in Hya</summary>

[![The model explains the change. A separate sh test.sh run in Hya prints 5/5 passed and exit code 0.](../assets/quickstart/verification.png)](../assets/quickstart/verification.png)

</details>

<details>
<summary>Still at 4/5, or did something else change?</summary>

If you denied an edit, it may not have happened. Ask Hya to explain the failed check and retry only the change to `shipping.sh`. If the tests changed, start with a [fresh example](#3-open-the-practice-shop) in a new terminal. If a command failed, resolve that error before trusting the result.

</details>

<details>
<summary id="5-review-diff-and-undo">Optional · Review the fix, undo it or try it again</summary>

Type `!cat shipping.sh` in Hya to read the file. One possible fix changes “more than $100” to “$100 or more”.

```diff title="Example · shipping.sh"
-    if [ "$1" -gt 100 ]; then
+    if [ "$1" -ge 100 ]; then
```

**Try it in reverse.** If Hya used the file editor, `/undo` can restore the earlier file. Use `/redo` to bring the fix back. Changes made only through shell commands aren’t restored. The practice folder stays on your computer.

</details>

<details>
<summary>Optional · Try your own project and review Git changes</summary>

Open a new terminal in your project folder and run `hya`. Review [project trust](../guide/projects-and-permissions.md) for that folder. If it’s a Git project with a baseline, use `/diff` to inspect edits.

</details>

<details>
<summary>Everyday cheat sheet</summary>

<a id="everyday-cheat-sheet"></a>

Press **`?`** on an empty input box anytime to search every command and shortcut.

| Input | Action |
| --- | --- |
| `Enter` / `Shift+Enter` (`Ctrl+J`) | Send message / insert a newline |
| `@filename` | Mention a project file with fuzzy search |
| `!git status` | Run a shell command directly in the chat |
| `/model` · `/effort` | Switch AI models or adjust reasoning effort (`low` … `max`) |
| `/diff` · `/undo` · `/redo` | Inspect Git changes or rewind/restore turns and file edits |
| `/new` · `/sessions` | Start a fresh chat or switch between saved sessions |
| `Esc` | Interrupt a running turn or close an open panel |
| `Ctrl+D` (empty input) | Detach TUI while leaving the session active in the background |
| `Ctrl+C` twice (or `/exit`) | Exit Hya and archive the current session |

</details>

Continue to [Basic Usage](../guide/overview.md) or explore [Interactive Mode](../guide/interactive.md) and [Commands & Keybindings](../reference/commands-and-keybindings.md).

# desktop-operation 仕様書

Windows デスクトップ自動化のための MCP サーバー `desktop-operation` の仕様を定義する。

## 全体方針

- 一部の MCP クライアントは配列や真偽値を JSON 文字列で送る。`bool` と配列を受け取るパラメータは、ネイティブの型に加えて JSON 文字列からの変換にも対応する。
- 期待される失敗や業務エラーの扱いはツールごとに定める。
  - 引数エラー、想定外の例外、および操作系ツール・`FileSystem`・`Wait`・`WaitFor`・`Record`・`Scrape`・`CaretInfo`・`Process` の失敗は MCP の `isError` を付けて返す。
  - `Snapshot` と `Screenshot` は引数エラーのみ `isError` とし、取得失敗はエラー文字列のテキスト応答で返す。
  - `PowerShell`、`Registry`、`Clipboard`、`Doctor` は業務エラーをテキスト応答で返す。
- 既定ではマウス・キーボード・フォーカスを使わず、UI Automation、ウィンドウメッセージ、`PrintWindow` で背面ウィンドウを操作する。
  - 対象ツールは `InvokeElement`、`Click`、`Type`、`Scroll`、`Move`、`Shortcut`、`MultiSelect`、`MultiEdit`、`App` の 9 つ。
  - これら 9 ツールは共通パラメータ `headed: bool`（既定 `false`）を持つ。`headed=true` を指定した呼び出しだけマウス・キーボード・フォーカスを使う。
  - 背面経路で実行できない呼び出しはエラーで拒否する。
  - 操作から 3 秒間は `LockSetForegroundWindow` でアプリが前面に出るのを防ぎ（クリック、Alt、Windows キーで解除する）、それでも前面に出た場合は元のウィンドウを前面に戻す。
  - `WINDOWS_MCP_BACKGROUND=1`（`true` / `on`）またはロック中のセッションでは `headed=true` も拒否する。`WINDOWS_MCP_BACKGROUND=0`（`false` / `off`）では常に入力を使う。
  - 以下の各節にある座標クリックやキー入力の手順は、入力を使う場合のものである。
- 上記 9 つの操作系ツールは、送った操作がアプリに届いたかを disposition で返す。
  - 表示文の 1 行目に `disposition: <値> (retry: safe|unsafe)` を置き、`structuredContent` に `disposition` と `retry_safe` を入れる。
  - `Sequence` では、操作を送る手順ごとの disposition を `structuredContent.steps` にも入れる。操作が戻った後に結果を確認できた手順（`opens_window` で待ったウィンドウが開いた、`title_excludes` の文字が操作前のタイトルにあり操作後に消えた）は `delivered_verified` とし、操作を送る手順がすべて確認済みなら全体も `delivered_verified` とする。
  - 表示文が JSON オブジェクトのとき（`App` の `launch_executable`）は、行を足さずにそのオブジェクトへ同じ 2 つのフィールドを追加する。
  - 値は次の 5 つで、`retry_safe` が `true` になるのは `not_delivered` のみである。
    - `not_delivered`: 何も送っていない。同じ呼び出しをやり直してよい。
    - `delivered_verified`: 送り、結果を読み返して求めた状態を確かめた（UIA で読み返した値や状態、開いたウィンドウ、前面に出たウィンドウ、指定どおりのウィンドウ位置と大きさ）。
    - `delivered_unverified`: 送ったが、結果を読み返していないか、読み返した結果が求めたものと違う。マウスとキーボードの入力は常にこれになる。
    - `partially_delivered`: 複数の操作のうち、前のものを送った後で次の操作が送る前に失敗した。
    - `delivery_uncertain`: 届いたかどうか分からない。
- 画面を読む・操作するツール（上記 9 つと `Snapshot`、`Screenshot`、`WaitFor`、`CaretInfo`）の 1 回の呼び出しには上限時間を設ける。
  - 上限は 10 秒に、呼び出しが指定した待ち時間（`InvokeElement` の `wait_timeout`、`WaitFor` の `timeout`）を足したものとする。`Snapshot` は 10 秒と、`timeout_ms` に 2 秒を足した時間の長いほうとする。`Type` は 1 文字につき 0.1 秒を足し、`MultiEdit` は 30 秒とする。
  - 上限を過ぎた呼び出しは、結果を待たずに `isError` で返す。表示文には、そのとき画面にある標準ダイアログ（`#32770`）のタイトル、本文、ボタン名を書く。ダイアログの文字は 1 秒まで読み、それ以降のダイアログは文字を読まずに挙げる。操作系ツールの disposition は `delivery_uncertain` とする。
  - 返す前に、呼び出しが読む・操作するプロセスのダイアログ（なければ画面にある最初のダイアログ、ダイアログがなければそのプロセスの窓）を最前面に出し、画面からその範囲を写した画像を添える。最前面に出すのは `headed` の指定によらない。返すまでに画面を読む時間は 3 秒までとし、超えたらダイアログを挙げずに返す。
  - 呼び出しが読む・操作するプロセスに、呼び出しの開始後に標準ダイアログが出たら、上限を待たずに同じ形で返す。開始時にすでに出ていたダイアログでは返さない（そのダイアログに答える呼び出しを打ち切らないため）。待ち始めるのは開始から 2 秒後（`Snapshot` は `timeout_ms` に 2 秒を足した時間）で、その後は 0.25 秒ごとに確かめる。呼び出し元が待ち（`wait_for`、`wait_for_gone`）を指定した `InvokeElement` と、`WaitFor`、`Screenshot` には適用しない。
  - 打ち切った呼び出しはスレッド上で動き続ける。その呼び出しが持つ入力ロックと、操作対象のプロセスに対する待たせは、後続の呼び出しを止めない。
  - 打ち切った呼び出しが終わるまで、見つけたダイアログのプロセスは UI Automation を使わず、ウィンドウメッセージで読んで操作する。
- 曖昧一致（fuzzy マッチ）のしきい値は次のとおりとする。
  - `App` のアプリ名検索とウィンドウタイトル検索は score_cutoff 70。ウィンドウ検索ではクエリがタイトル以下の長さのときに `partial_ratio` も併用し、同点なら最短のタイトルを採用する。
  - どのタイトルにも一致しないウィンドウ名は、開いているメニューなどポップアップの名前、実行ファイル名とパッケージ名の順に探す。同じ程度に一致するウィンドウが複数あれば何もせず、候補を `"pid:N タイトル"` の形で挙げる。1 つを選んだときは、ほかの候補を応答の末尾に書く。一致するのが非表示のウィンドウや別の仮想デスクトップのウィンドウだけなら、その旨を返す。
  - `Process` の `list` モードでの名前フィルタは `partial_ratio > 60`。

---

## 1. App

アプリケーションを起動し、ウィンドウを操作する。

modes: `launch` / `launch_executable` / `resize` / `switch` / `close` / `minimize` / `maximize` / `restore`

| param | type | default |
|---|---|---|
| mode | enum | `"launch"` |
| name | string? | null（`launch_executable` 以外で使う。`launch`・`switch`・`close` では必須。Start Menu または開いているウィンドウに fuzzy マッチ） |
| window_loc | [x,y]? | null（resize 用） |
| window_size | [w,h]? | null（resize 用） |
| executable | string? | null（launch_executable 必須。パスを展開・解決して存在を確かめる。区切りのない名前は `PATH` から探す） |
| args | [string]? | null（launch_executable のみ） |
| cwd | string? | null（launch_executable のみ。存在するディレクトリ必須） |
| snapshot | bool | false（対象ウィンドウの Snapshot を応答に追記し、要素 id を発行する） |
| headed | bool | false（共通） |

- モード外のパラメータが混在している場合はエラーを返す。
- `launch_executable`: シェルを経由せず実行ファイルと引数を直接起動し、標準入出力は null に向ける。JSON `{"pid","executable","args","cwd","window"}` を返す（disposition の 2 フィールドを含む）。起動したプロセスのウィンドウが現れるまで最大 10 秒待ち、`window` に `pid:N タイトル` を入れる。プロセスが別のプロセスへ処理を渡して終わったときは、同じ実行ファイル名のプロセスが新しく出したウィンドウを採用する。コンソール用のプログラムでは待たず、`window` を null にする。
- `launch`: `Get-StartApps`（PowerShell）で Start Menu の一覧を取得して fuzzy(70) で検索し、パスなら `Start-Process`、AppID なら `ShellExecute` で `shell:AppsFolder\<AppID>` を開く（失敗時は `"Invalid app identifier"`）。一覧はプロセス内にキャッシュし（サーバー起動時にバックグラウンドで取得し、`App` 無効時は取得しない）、名前が見つからないときだけ取り直す。起動後は PID からウィンドウ出現を最大 10 秒待つ。起動前から存在したウィンドウは、1.5 秒経っても新しいウィンドウが現れない場合のみ採用する。`headed=false` では起動したウィンドウを背面に置く。`snapshot=true` では要素数が 2 回続けて同じになるまで（最大 3 秒）撮り直す。応答は `"{Name} launched."` / `"Launching {Name} sent, but window not detected yet."` / `"{name} not found in start menu."`。
- `resize`: `MoveWindow` で移動・リサイズする。最小化されているウィンドウは背面のまま復元してから変更し、最大化されているウィンドウは拒否する。応答は `"{name} resized to {w}x{h} at {x},{y}."`。
- `switch`: `headed=true` が必須。`AttachThreadInput` + `SetForegroundWindow` + `BringWindowToTop` + `SetWindowPos` で前面に出す。応答は `"Switched to {Name} window."` など。
- `close`: 閉じるボタンと同じ `WM_CLOSE` を送り、最大 1.5 秒待つ。閉じた、非表示になった（アプリは動き続けている）、保存の確認などのダイアログが開いた（文とボタンを返す）、まだ開いている、のどれかを返す。ダイアログの答えを待っているウィンドウには送らない。
- `minimize` / `maximize` / `restore`: ウィンドウの状態を変えて読み返す。手前のウィンドウは手前のままにする。
- 対象が見つからない、起動・サイズ変更・切り替えができないなど何も実行しなかった場合は `isError` を返す。起動を指示したがウィンドウをまだ検出していない場合は成功とする。

## 2. DisplayInventory

アクティブなディスプレイの配置と DPI 情報を取得する。パラメータなし。

- `EnumDisplayMonitors` + `GetMonitorInfoExW` + `GetDpiForMonitor`（Shcore）で取得する。
- ディスプレイごとの JSON 配列を返す。フィールドは `index`, `device`, `primary`, `bounds`, `work_area`, `resolution`（`"WxH"`）, `orientation`, `effective_dpi`, `scale`。
- `index` は `ATTACHED_TO_DESKTOP` のみを数えた 0 始まりで、`Snapshot`・`Screenshot`・`Record` の `display` パラメータと同じ番号空間を使う。

## 3. PowerShell

PowerShell コマンドを実行する。

| param | type | default |
|---|---|---|
| command | string | 必須 |
| timeout | int 秒 | 30（0〜3600 にクランプ） |
| cwd | string? | null（ユーザーのホーム。フォルダーでなければコマンドを実行せずに終了コード 1 を返す） |

- 応答は常に `"Response: {output}\nStatus Code: {code}"`。
- 標準出力・標準エラー出力はそれぞれ最大 1 MiB を保持し、超過時は省略された旨を表示する。終了コードが 0 以外のときは stdout と stderr の両方を含める。
- `pwsh` を優先し、なければ Windows PowerShell 5.1 を使う。
- UTF-8 出力設定プレフィックス付きのブートストラップを `-NoProfile -EncodedCommand`（UTF-16LE を base64 化。5.1 のみ `-OutputFormat Text` を追加）で起動する。コマンドは stdin から base64(UTF-8) で受け取り（`cwd` があれば空白を挟んで続ける）、script scope に dot-source して実行する（最終文失敗で exit 1、構文エラーは無出力で exit 1）。
- 起動時間（約 500ms）を呼び出しの外に出すため、各呼び出しの後に次回用のシェルを 1 つ事前起動しておく。コマンドごとに新しいプロセスで実行する点は変わらない。起動時とシェルまたは環境変数が変わっていれば破棄して起動し直す。
- stdin はコマンド送信後に閉じる（MCP の stdio パイプは継承しない）。シェルはユーザーホームで起動し、`cwd` があればコマンドの前にそこへ移る。`NO_COLOR=1` を設定し、サーバーにコンソールがない場合は `CREATE_NO_WINDOW` で起動する。
- HKLM/HKCU の `Environment` から欠損している環境変数を補完する（`PATH` は継承を優先して追記し大小文字無視で重複除去、`PATHEXT` にはフォールバックを持つ）。
- タイムアウト時は `CTRL_BREAK_EVENT` を送り、2 秒の猶予後に `taskkill /PID x /T /F` でプロセスツリーを強制終了する。応答は `("Command execution timed out", 1)`。
- 終了コードが 0 以外かつ `"Access is denied"` を含み非管理者の場合は、管理者権限のヒントを追記する。

## 4. FileSystem

ファイルおよびディレクトリを操作する。

modes: `read` / `write` / `edit` / `copy` / `move` / `delete` / `list` / `search` / `info`

| param | type | default |
|---|---|---|
| mode | enum | 必須 |
| path | string | 必須（相対パスはデスクトップ基準で解決） |
| destination | string? | copy/move 必須 |
| content | string? | write 必須 |
| old_text / new_text | string? | edit 必須（両方指定） |
| pattern | string? | search 必須（glob）/ list 任意 |
| content_pattern | string? | search 任意（glob 一致ファイル内を正規表現で検索） |
| recursive | bool | false（list/search の再帰、delete の非空ディレクトリ削除） |
| append | bool | false（write 用） |
| overwrite | bool | false（copy/move 用） |
| dry_run | bool | false（delete 用。削除対象を表示するだけで削除しない） |
| offset / limit | int? | null（read の行範囲。offset は 1 始まり、負値は末尾からの行数） |
| encoding | string | `"utf-8"`（WHATWG ラベル: `utf-8`, `utf-16le`, `shift_jis`, `windows-1252` 等） |
| show_hidden | bool | false |

- 機密ファイル保護: `.env*`, `id_rsa*`, `id_dsa*`, `id_ecdsa*`, `id_ed25519*`, `credentials*`, `.git-credentials*`, `.htpasswd*`, `.npmrc`, `.netrc`, `_netrc`, `.pypirc`, `.pgpass`, `*.pem`, `*.key`, `*.pfx`, `*.p12`, `*.ppk`（パス名および実体解決先）への `read`/`write`/`edit`/`copy`/`move`/`delete` は既定で拒否する。`WINDOWS_MCP_ALLOW_SENSITIVE_FILES=1` で許可できる。
- エラーは `"Error: ..."` の整形文字列で返し、`isError` を付ける。権限エラー時は非管理者であれば昇格ヒントを追記する。
- `read`: 上限 10 MB。応答は `"File: {path}\n{content}"`、行範囲指定時は `"File: {path}\nLines {s}-{e} of {total}:\n{content}"`。
- `write`: 親ディレクトリを自動作成する。応答は `"Written to {path} ({size:,} bytes)"`、append 時は `"Appended to ..."`。
- `edit`: `old_text` がファイル内に 1 か所だけ完全一致する場合にのみ `new_text` へ置換する。0 件なら最も近い行を表示してエラー、複数件なら件数を表示してエラーとする。上限 10 MB。応答は `"Edited {path} (1 replacement)"`。
- `copy` / `move`: ファイルとディレクトリの双方に対応する。コピー先・移動先が存在し `overwrite=false` の場合はエラー。
- `delete`: 空でないディレクトリの削除には `recursive=true` が必須。`dry_run=true` で削除せずに予定対象を一覧表示する。
- `list` / `search`: `[DIR ]` / `[FILE]` の行をディレクトリ優先でソートし、500 件で打ち切る。サイズは B/KB/MB/GB（小数 1 桁）。`content_pattern` 指定時は `path:line: matched text` 形式で返す。
- `info`: Path / Type / Size / Created / Modified / Accessed / Read-only に加え、ディレクトリなら Contents、ファイルなら Extension を返す。

## 5. Registry

Windows レジストリを読み書きする。Windows Registry API を直接呼び出す。

modes: `get` / `set` / `delete` / `list`

| param | type | default |
|---|---|---|
| mode | enum | 必須 |
| path | string | 必須（PowerShell 形式: `HKCU:\Software\...`, `HKLM:\...` など） |
| name | string? | get/set 必須、delete で省略するとキー全体を削除 |
| value | string? | set 必須 |
| type | enum | `"String"`（`String` / `ExpandString` / `Binary` / `DWord` / `MultiString` / `QWord`） |

- 対応ルートは `HKCU`/`HKEY_CURRENT_USER`, `HKLM`/`HKEY_LOCAL_MACHINE`, `HKCR`/`HKEY_CLASSES_ROOT`, `HKU`/`HKEY_USERS`, `HKCC`/`HKEY_CURRENT_CONFIG`。
- `set`: キーが存在しなければ自動作成する。応答は `'Registry value [{path}] "{name}" set to "{value}" (type: {type}).'`。
- `get`: 応答は `'Registry value [{path}] "{name}" = {value}'`。
- `delete`: `name` 省略時はキー全体を削除する。
- `list`: 値一覧とサブキー一覧を返す。

## 6. Snapshot

デスクトップの状態と UI Automation ツリーを取得する。

| param | type | default |
|---|---|---|
| scope | `"foreground"` \| `"all"` | `"foreground"` |
| window | string? | null（単一アプリの代表ウィンドウのタイトル曖昧検索。`scope=all` と併用不可） |
| timeout_ms | int | 単一ウィンドウ 2000 / `scope=all` 8000（範囲 100..=30000） |
| use_vision | bool | false（`window` を指定し `display` を省くと対象ウィンドウのみ撮影） |
| use_dom | bool | false（ブラウザ DOM 抽出。`use_ui_tree=true` 必須） |
| use_annotation | bool | true（`use_vision=true` 時の番号バウンディングボックス描画） |
| use_ui_tree | bool | true |
| width_reference_line / height_reference_line | int? | null（グリッド線描画。両方指定で有効） |
| display | [int]? | null（アクティブディスプレイ index の配列。キャプチャ領域を和集合に制限） |
| summary | bool | false（ウィンドウ・種別ごとの要素件数のみを返す） |
| find | string? | null（名前または automation id にこの文字列を含む要素のみを返す） |
| find_value | bool | false（`find` を入力欄の値、選択中の項目、一覧の行のほかの列にも照合する） |
| full_value | bool | false（一致した入力欄またはコンボボックスが 1 つのとき、値を省略せずに返す） |
| role | string? | null（指定した control type の要素のみを返す。`find` と併用可） |
| root_id | uint64? | null（この id の要素、またはほかの要素が `parent` に挙げた要素と、その内側だけを読む。`window`・`scope`・`display` と併用不可） |
| max_elements | int? | null（`find`・`role` で絞った後に出す要素の行数の上限） |

- `root_id` を指定した走査は、その要素から下だけを読む。それより前の Snapshot が同じウィンドウの外側の要素に付けた id は使い続けられる。
- `find` の一致が 0 件で、値に一致した要素があれば件数を返す。`find_value=true` で 0 件なら、隣の欄を読めなかったラベルを最大 5 件挙げる。
- `full_value` では、コンボボックスとその中の入力欄を 1 つと数える。値を読めないときは、その理由を返す。
- チェック欄のある一覧では、行ごとにチェックの状態を選択とは別に示す。ウィンドウメッセージで読んだ一覧は、見えている項目の範囲を示す。項目をアプリが描画していてチェックの状態を取得できないときは、不明であることを示す。
- スライダーの値は「位置 (最小-最大)」で示し、単位は推定しない。
- 表が行の位置を返さないときは `row position unknown`、行が表示範囲の外にあるときは `not in view` と示し、クリックする座標の代わりに表の範囲を出す。
- 走査は、指定したウィンドウ、それが所有するウィンドウ、同じアプリのポップアップだけをたどる。UI Automation が別のアプリのウィンドウを子要素として返しても読まない。
- 同じ名前のツリー項目が複数あるときは、それぞれの親項目の名前を添える。MDI の文書は `tabitem` として出し、`select` で切り替える。
- UIA 走査は既定でフォアグラウンドアプリ（同一アプリケーションに属するポップアップや UWP の Frame/Core ペアを含む）のみを対象とする。`window` 指定時はそのウィンドウと同一アプリのウィンドウを走査し、`scope=all` は全ウィンドウを走査する。
- ロック中のセッションでは `window` を指定した走査のみ許可する（`scope=foreground` と `use_vision=true` は拒否する）。
- `timeout_ms` は UIA 走査全体のソフトな期限である。期限切れ時は取得済み要素を返し、UI Tree に truncated 表示を含める。遅いプロバイダの呼び出しは期限を超過し得る（応答に表示する）。IA2 フォールバックも同じ期限と、訪問 5000 件・深さ 128 の上限を使う。
- 応答は `[テキスト]` または `[テキスト, PNG 画像]`。テキスト構造は次のとおりである。`window` か `root_id` を指定し、UI ツリーを読むときは、`UI Tree:` より前の行を省く。
- 値の改行とタブは `␍`・`␊`・`␉` で示し、`\` などのほかの文字はそのまま出す。`Type` と `MultiEdit` が返す値も同じ書き方にする。`full_value` だけは JSON の書式で返す。

```
Cursor Position: (x, y)
Screenshot Size: (W,H)  ← 縮小時は Screenshot Original Size + Screenshot Coordinate Scale
Screenshot Coordinate Transform: ...  ← 原点が (0, 0) 以外のとき
Visible Displays: ...
[Screenshot Backend: ...]  ← use_vision 時
[Screenshot Warning: ...]  ← 画像がほぼ真っ黒だったとき

Active Desktop: / All Desktops: （仮想デスクトップ名テーブル）
Focused Window: / Opened Windows: （Name Depth Status Width Height Handle テーブル）

UI Tree:
desktop
├── window "..."
│   ├── (x,y) controltype "name" [action: click]
```

- 画像は 1920x1080 を上限とし、`WINDOWS_MCP_SCREENSHOT_SCALE`（0.1–1.0）を乗算して Lanczos3 で縮小する。
- `interactive_nodes` と `scrollable_nodes` をサーバー状態に保持し、後続の `InvokeElement`・`Click` 等の `element_id` / `label` 解決に使う。Snapshot 未実行での参照は `"Desktop state is empty. Please call Snapshot first."` を返す。
- 各要素は Snapshot 世代を含む `element_id`、`parent_id`、所有 HWND、その所有プロセス（PID と開始時刻）、`RuntimeId`、`AutomationId`、`ControlType`、bounds、対応 semantic actions を保持する。
- サーバーは Snapshot を最大 16 件保持する。同じウィンドウを走査した新しい Snapshot が出ると、過去の Snapshot の `element_id` は、新しい Snapshot に同じウィンドウ・同じ所有プロセス・同じ種別・`AutomationId`・名前の要素があるときだけその要素に解決する（`RuntimeId` が一致するもの、なければ一意に一致するもの）。応答には要求された `element_id` を使う。見つからない要素と、上限を超えた最古の Snapshot の `element_id` は `stale` エラーで拒否する。
- ブラウザで `use_dom=true` の場合、UIA の Document 要素からページ内容を取得する。Document が無く、ウィンドウクラスが Gecko のもの（`MozillaWindowClass` / `MozillaDialogClass`）なら、IA2 フォールバックで取得する。IA2 からも画面に見えるページの要素を読めなければ、通常の UIA 要素を返す。
- モーダルダイアログ検出時はそのウィンドウの蓄積ノードをクリアする。
- ウィンドウ列挙は `EnumWindows` + `Progman` + `Shell_TrayWnd` を使い、現在の仮想デスクトップのみを対象とし、自サーバーのオーバーレイを除外する。
- 子要素の走査順は文書順とする。
- 取得エラー時は `"Error capturing desktop state: {e}. Please try again."` をテキストで返す。

## 7. Screenshot

UI ツリーを省略して高速にスクリーンショットを取得する。

| param | type | default |
|---|---|---|
| use_annotation | bool | false（インターフェース互換のため受け付けるが現在は無視） |
| width_reference_line / height_reference_line | int? | null（グリッド線。両方指定で有効） |
| format | `png` \| `jpeg` \| `webp` | `"png"`（`webp` は可逆圧縮） |
| display | [int]? | null（対象ディスプレイ index。`window` と併用不可） |
| window | string? | null（タイトル曖昧一致で 1 ウィンドウのみ撮影。他ウィンドウに隠れていても可） |

- `window` 未指定時は `Snapshot` の `use_vision=true, use_ui_tree=false, use_dom=false` と同等で、UI Tree セクションの代わりに固定文 `"UI Tree: Skipped for fast screenshot-only capture. Call Snapshot when you need interactive or scrollable elements."` を出力する。
- `window` 指定時は `PrintWindow(PW_RENDERFULLCONTENT)` でそのウィンドウだけを撮影する（最小化時はエラー）。応答しないウィンドウや自己描画できないウィンドウを別のプロセスのウィンドウが覆っている場合は、画像を返さずに理由を返す。覆われておらず自己描画できない場合は画面領域のキャプチャへフォールバックし、`Screenshot Backend` 行にその旨を記載する。常に `Screenshot Window`・`Screenshot Region`・`Screenshot Coordinate Transform` を出力する。
- 応答は `[テキスト, PNG 画像]`。キャップ・スケール・座標変換案内・真っ黒警告の仕様は `Snapshot` と同一。取得エラー時は `"Error capturing screenshot: {e}. Please try again."` をテキストで返す。

## 8. Click

座標または要素 id でコントロールをクリックする。

| param | type | default |
|---|---|---|
| loc | [x,y]? | null（`loc` / `label` どちらか必須） |
| label | int? | null（保持中 Snapshot の要素 id） |
| window | string? | null（`loc` を含むウィンドウ。`Sequence` では `@opened` も可。`label` とは併用不可） |
| button | `left` \| `right` \| `middle` | `"left"` |
| clicks | int | 1（0=hover, 1=single, 2=double, 3=triple） |
| modifier | string? | null（`shift` / `ctrl` / `alt` / `win`。クリック中のみ押下し、終了時に必ず解放） |
| headed | bool | false（共通） |

- `headed=false` では、修飾キーなしの左または右のシングルクリックと、左のダブルクリックだけを受け付ける。中ボタン・ホバー・トリプルクリック・右のダブルクリック・修飾キーはエラーで拒否する。
  - 左のシングルクリックは UI Automation で対象要素を押下する。テキスト入力欄は `Type` を使うよう促して拒否する。
  - UI Automation の選択（SelectionItem）がアプリのエラーで終わり、少し待っても項目が選ばれていなければ、効果がなかったものとして `Nothing was sent.` で終える。タブなどでは、これで下のメッセージで送るクリックに切り替わる。
  - UI Automation が何も送らずに失敗し（エラーが `Nothing was sent.` で終わる）、`loc` が指定されている場合は、その点の窓へ `WM_MOUSEMOVE`・ボタンを押す・離すメッセージを送る。右クリックは常にこの方法で送る。左のダブルクリックは `WM_LBUTTONDBLCLK` と `WM_LBUTTONUP` を送り、開いた窓や画像の変化を返す。カーソルは動かず、窓も前面に出ない。
  - 送り先は、`window` を指定したときはその窓（点が窓の外なら拒否）、直近の Snapshot の窓がその点を含めばその窓、なければその点に見える窓の、点の下にある最も深い子ウィンドウとする。窓がダイアログで無効になっていれば送らずにエラーにする。
  - 本物のマウスの位置やボタン状態を見るコントロール（KV STUDIO のユニット IO 変数の表など）には効かない。応答は「メッセージで送った」と書き、disposition は `delivered_unverified` とする。
- `headed=true` では実マウスで入力する。応答は `"{Hover|Single|Double|Triple} {button} clicked at ({x},{y})."`。

## 8.1 InvokeElement

UI Automation パターンで要素を直接操作する。

| param | type | default |
|---|---|---|
| element_id / element_ids | uint64? / [uint64]? | `element_id`・`element_ids`・`find`/`role` のいずれか必須（id 指定と `find`/`role` の併用は不可） |
| action | enum | `"auto"`（`invoke` / `select` / `add_to_selection` / `toggle` / `check` / `uncheck` / `expand` / `collapse` / `context_menu` / `double_click`） |
| find | string? | null（id の代わりに名前または automation id の部分一致で検索。完全一致を優先） |
| role | string? | null（control type で絞り込む。`find` と併用可、単独指定も可） |
| window | string? | null（`find`/`role` の検索対象ウィンドウ。省略時は直近 Snapshot のウィンドウ） |
| wait_for / wait_for_gone | string? | null（実行後、アプリにこの文字列が現れる／消えるまで待つ。`wait_for_gone` は、開いている窓の題名に残っている間も待つ） |
| wait_timeout | float | 10.0（両方の待機を合わせた上限。`0 < t <= 120`） |
| fallback_to_click | bool | false（対応パターンがないときに検証済み座標クリックへフォールバック。`headed=true` 必須） |
| report_text | bool? | null（既定は短時間確認。`true` は最長 0.4 秒ポーリング、`false` は変化テキストと新規要素一覧を省略） |
| headed | bool | false（共通） |

- 要素は所有ウィンドウ内で `RuntimeId` により再解決する。見つからない場合は、`ControlType`・`AutomationId`・`Name` の組が取得時も現在もウィンドウ内に 1 つだけのときに限り同じ要素とみなす。
- 所有ウィンドウの HWND が取得時と別のプロセス（PID または開始時刻が異なる）のものになっていれば拒否する。
- `element_ids` に複数指定した場合は順に実行し、失敗した要素で停止する。
- `find` / `role` 指定時は対象ウィンドウを再取得して Snapshot として保持する。一致が 1 件かつ走査完了時のみ実行し、0 件・複数件・走査タイムアウト時は何も実行せず候補を最大 10 件（id 付き）列挙して拒否する。使える要素が 0 件で、無効（グレーアウト）な要素が一致したときは、それが無効であることと名前を挙げて拒否する。
- `auto` は `Invoke` → `SelectionItem.Select` → `Toggle` → `ExpandCollapse` の順で利用できるパターンを実行する。`check` / `uncheck` / `expand` / `collapse` はすでにその状態なら何も送らない。
- `report_text != false` のとき、対象ウィンドウの最後の Snapshot から新たに現れたテキスト（要素名と入力値、入力値は 200 文字まで）を最大 15 件報告する。同時にウィンドウを再取得して Snapshot として保持し、新たに出現した名前付き・AutomationId 付きコントロールを最大 25 件（id 付き）報告する。`wait_for` / `wait_for_gone` の成立時に対象ウィンドウを最後まで読めていればその結果を再利用する。
- 標準ボタンを 1 つ押したときは、ウィンドウの画像が変わるか 0.3 秒たった時点で読み取りを始め、押してから 0.3 秒までに開くウィンドウをその間も待つ。読み取り中に画像かウィンドウの構成が変わったら読み直す。応答の上限に間に合わず読み直せないときは、読み取り中に変わった可能性があることを応答に書く。
- 候補が複数のウィンドウにまたがるときは、それぞれの所属ウィンドウと、覆われているかどうか（`[covered]`）を添える。展開中の一覧の項目を親ウィンドウも挙げているときは、一覧の側の項目を操作する。
- コンボボックスの一覧から項目を選んで一覧が閉じたときは、開いたままのウィンドウの名前と、コンボボックスの現在の値を返す。
- `double_click` は行の文字がある位置へ送る。応答では、行の選択が変わったかどうかと、ダブルクリックでウィンドウが開いたか画像が変わったかを分けて示す。送る前に選んだ行の選択が外れていれば、それも示す。
- 操作した要素のほかに状態が変わったコントロールがあれば、前後の状態とともに挙げる。文字の変化がなくウィンドウの画像が変わったときは、その範囲を返す。フォーカスや選択が移っただけでも画像は変わるので、画像の変化では `confirmed` を `true` にしない。
- `fallback_to_click=true` は明示指定時だけ許可し、保存された中心が現在の所有ウィンドウと要素 bounds 内にあることを検証する。
- 応答は表示文に加えて `structuredContent` で返す。

| field | 内容 |
|---|---|
| outcome | `completed` / `dialog_opened`（答えを求めるダイアログが開き、待ちを途中で終えた。`message` に文とボタンを書く）/ `stopped`（要素の操作に失敗して停止）/ `wait_timed_out` / `refused`（何も実行していない） |
| elements[] | 要求順に `element_id`、`sent`（`yes` / `no` / `unknown`）、`confirmed`、分かる場合は `action` と `state` |
| waits[] | `text`、`gone`、`met` |
| opened_windows[] | 開いたウィンドウのタイトル |
| new_elements[] | 新たに現れたコントロール（最大 25 件: `element_id`, `control_type`, `name`, 任意で `automation_id`, `state`。同名のツリー項目には親項目の名前 `under`） |
| new_elements_not_listed | 25 件を超えた分の件数（超過時のみ） |
| message | 表示文（disposition 行および新規要素リストを除く） |
| disposition, retry_safe | 全体方針の disposition。要素ごとの `sent` と `confirmed` から決める |

- `confirmed` は、状態を読み戻せた場合、ウィンドウが開いた場合、閉じたウィンドウを確認した場合、または操作前の状態では成立しない待機が成立した場合に `true` にする。
- エラー時は表示文の末尾にも各要素の `sent` と `confirmed` を書く。
- 入力ロックは操作の送信までとし、待機とテキスト報告の間は保持しない。その間、同じプロセスへの操作と、マウス・キーボードを使う操作は待たせる。

## 8.2 マウス入力

`headed=true` 時のマウス操作は `SendInput` で行う（`MOUSEEVENTF_ABSOLUTE` + `MOUSEEVENTF_VIRTUALDESK` で仮想スクリーン全体に正規化）。

- ダブル・トリプルクリックの間隔は `GetDoubleClickTime() / 2`。
- クリック時のボタン押下時間は既定 15ms（`WINDOWS_MCP_CLICK_HOLD_MS` で 0–1000ms に変更可能）。
- 操作後の待機時間は既定 20ms（`WINDOWS_MCP_INPUT_SETTLE_MS` で 0–5000ms に変更可能）。

## 9. Type

テキスト入力欄へ文字を入力する。

| param | type | default |
|---|---|---|
| text | string | 必須 |
| loc / label | | `headed=false` ではどちらか必須。`headed=true` で両方を省くと、キーボードフォーカスのある欄へ入力する（直近の Snapshot とは別のプロセスが前面なら拒否） |
| clear | bool | false |
| caret_position | `start` \| `idle` \| `end` | `"idle"` |
| press_enter | bool | false |
| headed | bool | false（共通） |

- `headed=false`: UI Automation で値を設定して読み戻す。`clear=true` で置換、`caret_position=start` で先頭追記、それ以外は末尾追記。パスワード欄の値は読み返さない。コンボボックスは一致する項目を選択し、スライダーは数値へ移動する。書き込みでウィンドウが開いたときは、そのタイトル、文、ボタンの id を返す（`MultiEdit` も同じ）。上下ボタン付きの数値欄は内側の入力欄へ書く。読み取り専用または無効な欄は、送る前に拒否する。読み戻した値が長いときは、途中で切ったことを示す。1 行の入力欄では、読み戻したのは文字だけで、アプリが後で確認または適用する場合があることを示す。上下ボタンから範囲を取得できる数値欄では、範囲と、入力値が範囲外かどうかを示す。`press_enter=true` では値を設定した後、その点へクリックと Enter キーをメッセージで送る。
  - UI Automation が何も送らずに失敗し、`loc` が指定されている場合は、その点へクリックをメッセージで送り、その点の部品がフォーカスを持ったら文字を `WM_CHAR` で送る（`press_enter=true` なら続けて Enter の `WM_KEYDOWN` / `WM_KEYUP`）。この経路では `clear=true` を拒否し、`caret_position` は使わない。disposition は `delivered_unverified` とする。
  - 本物のマウスやキーの状態を見るコントロールには効かない。KV STUDIO のユニット IO 変数の表では、セルの選択が動かない。
  - 別のセルへの上書きを防ぐため、キャレットのない部品には最初の 1 文字（空白が続く間はそれも 1 文字ずつ）を先に送り、入力欄がどこに開くかを確かめる。押した点に開けば、残りの文字と Enter を入力欄へ送る。別の所に開けば Escape で取り消してエラーを返す。Escape でダイアログごと閉じるおそれがあるときは、開いたまま残してその旨を返す。入力欄が開かなければ残りも部品へ送り、どのセルに入ったかは分からないと返す。別の窓が開いた場合や、アプリが 2 秒応答しない場合は、残りを送らない。
  - `press_enter=true` の後、窓に文字が見えないときは、欄のあった場所の部品を読めた場合だけ、アプリが文字を捨てたと返す。読めない場合は、確定したか分からないと返す。
- `headed=true`: クリックでフォーカス → キャレット移動（`start`=Home / `end`=End）→ `clear=true` なら Ctrl+A → Backspace → 入力。クリックから 1 秒経ってもアクティブウィンドウが変わらずクリック先アプリにもキー入力が届かない場合は入力せずにエラーにする（`label` 指定時は覆われていない部分をクリックする）。UTF-8 で 20 バイト以上かつ `\n`・`\t`・`\r` を含まない文字列は、クリップボードがテキスト形式のみのときにペーストで入力し（元の内容を保存して復元。外部で変更された場合は上書きしない）、それ以外は 1 文字ずつ `KEYEVENTF_UNICODE` で送信する（間隔 5ms。`\n`→Enter、`\t`→Tab）。部分入力はエラー、確認不能は警告を返し、二重送信を避ける。応答は `"Typed {text} at ({x},{y})."`。

## 10. Scroll

画面やスクロール領域をスクロールする。

| param | type | default |
|---|---|---|
| loc / label | | `headed=false` では必須、`headed=true` では任意（省略時は現在カーソル位置） |
| type | `horizontal` \| `vertical` | `"vertical"` |
| direction | `up` \| `down` \| `left` \| `right` | `"down"` |
| wheel_times | int | 1（0..=100） |
| modifier | string? | null（`shift` / `ctrl` / `alt` / `win`。`headed=true` 必須） |
| headed | bool | false（共通） |

- `type` と `direction` の不正な組み合わせはエラー文字列を返す（`isError` にはしない）。
- `headed=false`: 最寄りのスクロール可能コンテナを UI Automation でスクロールし、到達した位置を報告する。そのようなコンテナがない自前描画の領域にはホイールをメッセージで送り、画像が変わったかどうかを返す。`modifier` は拒否する。
- `headed=true`: `WHEEL_DELTA=120` 単位、notch 間隔 50ms。`horizontal` は Shift 押下 + 縦ホイールで代替する。応答は `"Scrolled {type} {direction} by {wheel_times} wheel times at ({x},{y})."`。

## 11. Move

マウスカーソルを移動またはドラッグする。`headed=true` が必須。

| param | type | default |
|---|---|---|
| loc / label | | どちらか必須 |
| drag | bool | false |
| from_loc | [x,y]? | null（`drag=true` 時のみ。省略時は現在カーソル位置） |
| duration | float? | null（0–10 秒。`drag=true` 時のみ） |
| headed | bool | false（共通） |

- `drag=false` で `from_loc` または `duration` を渡すとエラー。
- `drag=false`: `SetCursorPos` で即時移動する。応答は `"Moved the mouse pointer to ({x},{y})."`。
- `drag=true`: mouse-down → 移動（`duration` 指定時は線形補間）→ mouse-up。エラー時もガードにより mouse-up を保証する。応答は `"Dragged from ({sx},{sy}) to ({x},{y})[ over {d:.3f} seconds]."`。

## 12. Shortcut

キーボードショートカットを送信する。`headed=true` が必須。

| param | type | default |
|---|---|---|
| shortcut | string | 必須（例: `"ctrl+shift+esc"`, `"ctrl+plus"`） |
| headed | bool | false（共通） |

- `+` で分割し、エイリアス（`backspace`→`back`, `capslock`→`capital`, `scrolllock`→`scroll`, `windows`/`command`→`win`, `option`→`alt`, `plus`→`add`, `minus`→`subtract`）を解決して同時押しチョードとして送信する。
- 応答は `"Pressed {shortcut}."`。

## 13. Wait

指定秒数だけ待機する。

| param | type | default |
|---|---|---|
| duration | int 秒 | 必須（1〜60） |

- 応答は `"Waited for {duration} seconds."`。範囲外はエラー。

## 14. WaitFor

条件を満たすかタイムアウトするまでデスクトップを監視する。

| param | type | default |
|---|---|---|
| condition | string | 必須: `text_exists` / `text_gone` / `active_window` / `window_open` / `window_closed` / `element_exists` / `element_enabled` / `focused_element`（別名 `text`/`gone`/`window`/`open`/`closed`/`element`/`enabled`/`focused`、`-`→`_`、小文字化） |
| text | string? | 条件により必須（casefold 部分文字列一致） |
| automation_id | string? | null（要素の条件で、automation id が完全に一致する要素を待つ） |
| exact | bool | false（ウィンドウの条件で、タイトルを部分一致ではなく全体で照合する） |
| window_name | string? | `window_closed`（閉じるまで）、`active_window`（前面に来るまで）と `window_open`（前面かどうかを問わず開くまで）では待つタイトル。他の条件では調べるウィンドウ（前面でなくてよい。省略時はフォアグラウンド） |
| this_window_only | bool | false（`window_name` のウィンドウだけを調べ、そのダイアログと同じアプリのほかのウィンドウを除く。ウィンドウの条件では指定できない） |
| timeout | float | 10.0（`0 < t <= 120`） |
| interval | float | 0.1（`0 < i <= 5`） |
| use_dom | bool | false |

- 内部で画像なしの Snapshot 相当の走査を繰り返す。要素待機では利用可能な場合に UI Automation の変更通知で早期起床し、既定 `interval` のまま変化がない間は最大 0.4 秒間隔で再確認する。`focused_element` は `has_focused` メタデータを要求する。
- 成功時の応答は `"WaitFor condition '{cond}' satisfied after {elapsed:.2f}s and {n} attempt(s): {detail}."`。
- 要素の条件では、`{detail}` に一致した要素が属するウィンドウの名前を含める。
- `element_exists` は無効な要素も数える。
- 文字を待つ間に、対象のアプリが答えを求めるダイアログを出したら、待ちを終えてその文とボタンを返す。
- タイムアウト時はエラー（`isError`）を返す。読めなかったウィンドウがあれば、その名前と理由、読めなかった回数、同じアプリのほかのウィンドウの名前を含める。

## 15. Scrape

Web ページの内容を取得して Markdown 形式で返す。

| param | type | default |
|---|---|---|
| url | string | 必須 |
| query | string? | null（サンプリング要約時の焦点） |
| use_dom | bool | false |
| use_sampling | bool | true |

- `use_dom=false`: HTTP GET で取得して HTML を Markdown に変換する。タイムアウト 10 秒、本文上限 5 MiB。リダイレクトは手動で最大 5 hop まで追い、各 hop で SSRF を検証する（http/https のみ許可、認証情報付き URL 拒否、解決先 IP が private/loopback/link-local 等なら拒否）。
- `use_dom=true`: 前面ブラウザの DOM スナップショットからテキストを集約し、スクロール位置バナーを付ける。前景ウィンドウ由来であり要求 URL は未検証である旨を表示する。未検出時は `"No DOM information found. Please open {url} in browser first."`。
- `use_sampling=true`: MCP サンプリングで要約する。クライアント非対応時は変換済みテキストをそのまま返す。
- 応答は `"URL: {url}\nContent:\n{content}"`。

## 16. MultiSelect

複数項目を選択する。

| param | type | default |
|---|---|---|
| locs | [[x,y],...]? | `locs` / `labels` の少なくとも一方（併用可） |
| labels | [int,...]? | 要素 id の配列 |
| press_ctrl | bool | true（追加選択か置換選択か） |
| headed | bool | false（共通） |

- `headed=false`: UI Automation の選択パターンで各項目を選択する。
- `headed=true`: `press_ctrl=true` なら Ctrl を押下したまま各座標をクリックし、終了時に必ず Ctrl を解放する。応答は `"Multi-selected elements at:\n(x,y)\n(x,y)..."`。

## 17. MultiEdit

複数の入力欄のテキストを順に書き換える。

| param | type | default |
|---|---|---|
| locs | [[x,y,text],...]? | `locs` / `labels` の少なくとも一方（併用可） |
| labels | [[id,text],...]? | 要素 id と文字列の組 |
| headed | bool | false（共通） |

- 各要素へ `Type(clear=true)` 相当を順次適用する。書けないと分かる欄が 1 つでもあれば、どの欄にも書かずに拒否する。途中の欄で失敗したときは、どこまで書いたかを返す。
- `headed=false` では各欄の値を設定して読み戻す。
- `headed=true` では欄と欄の間で `input_settle_delay * 3` 待機してキー入力キューの混線を防ぐ。応答は `"Multi-edited elements at: (x,y) with text 'text', ..."`。

## 18. Clipboard

テキストクリップボードを読み書きする（`CF_UNICODETEXT`）。他プロセスによる一時占有に対してリトライする（最大 25 回、間隔 40ms）。

| param | type | default |
|---|---|---|
| mode | `get` \| `set` | 必須 |
| text | string? | `set` 必須 |

- `get`: `"Clipboard content:\n{data}"` または `"Clipboard is empty or contains non-text data."`。
- `set`: `"Clipboard set to: {text 先頭100文字}[...]"`。`text` 未指定時は `"Error: text parameter required for set mode."`。

## 19. Process

実行中のプロセスを一覧取得または終了する。

| param | type | default |
|---|---|---|
| mode | `list` \| `kill` | 必須 |
| name | string? | `list`: fuzzy(`partial_ratio > 60`) フィルタ / `kill`: 大小文字無視の完全一致（複数可） |
| pid | int? | `kill` の優先ターゲット |
| sort_by | `memory` \| `cpu` \| `name` | `"memory"` |
| limit | int | 20 |
| force | bool | false（互換性のため受け取るが無視される。Windows では常に `TerminateProcess` で強制終了する） |

- `list`: 直前 5 秒以内のサンプルを再利用して CPU 使用率を計測し、`"Processes ({n} shown):\n"` + PID / Name / CPU% / Memory テーブル（`"12.3%"`, `"456.7 MB"`）を返す。
- `kill`: `"Force killed: {name} (PID {pid})"` / `"No process with PID {pid} found."` / 権限不足ヒントなどを返す。

## 20. Notification

Windows トースト通知を送信し、通知センターにある通知を読む。送信では WinRT の `ToastNotificationManager`（`ToastGeneric` テンプレート、text 2 行）を直接呼び出す。

| param | type | default |
|---|---|---|
| mode | `send` \| `list` | `"send"` |
| title | string? | `send` 必須 |
| message | string? | `send` 必須 |
| app_id | string? | Windows PowerShell の Application User Model ID（`send` のみ） |

- `send` の応答は `'Notification sent: "{title}" - {message}'`。
- `list`: `UserNotificationListener` で、新しい順に最大 50 件の時刻、アプリ名、本文を返す。Windows の設定で許可されていなければ、その旨を返す。
- 失敗時は `isError` を返す。

## 21. Record

画面、指定ディスプレイ、または 1 ウィンドウをアニメーション GIF に録画する。ツール呼び出しは同期なので、録画中に他のツールを動かせるよう `start` と `stop` の 2 アクションに分ける。

| param | type | default |
|---|---|---|
| action | `"start"` \| `"stop"` | 必須 |
| fps | int | 5（1–10。`start` のみ） |
| max_duration | int | 30（1–60 秒。到達で自動停止。`start` のみ） |
| display | [int]? | null（`Screenshot` と同じ。`start` のみ） |
| window | string? | null（`Screenshot` と同じ。`display` と排他。`start` のみ） |
| path | string? | `%TEMP%\desktop-operation\record-YYYYMMDD-HHMMSS.gif`（絶対パス・既存ファイルは拒否。`start` のみ） |

- `start`: 最初のフレームを呼び出し側で撮って検証し、以降は背景スレッドで撮りながら 1 フレームずつ GIF に書き出す（メモリ使用量は録画時間に比例しない）。同時に実行できる録画は 1 つまで。
- 出力は 1280x720 に収まるよう縮小する（`WINDOWS_MCP_SCREENSHOT_SCALE` も適用する）。マウスカーソルは映らない。
- 画面が変わらない間は直前フレームの表示時間を延ばし、同一フレームを保存し直さない。
- 取得に失敗したフレームは飛ばし、連続 5 回失敗で録画を終える（それまでの内容は保存される）。
- `stop`: 保存先・GIF サイズ・フレーム数・秒数・ファイルサイズを返す。全フレームがほぼ真っ黒なら `Recording Warning:` を付ける。

## 22. Doctor

自動化環境の診断結果を JSON で返す。パラメータなし。常に成功応答で返す。

- `checks`: `uia_com`（UIA COM 初期化成否）、`monitor_count`（検出ディスプレイ数）、`dxgi`（DXGI キャプチャ可否）、`powershell`（見つかったシェル名または null）、`administrator`（管理者権限の有無）、`virtual_desktop_api`（仮想デスクトップ API 利用可否）。
- `blockers`: 動作を阻害する要因の配列（正常時は空配列）。

## 23. CursorPosition

現在のマウスカーソル座標をスクリーン座標で返す。パラメータなし。

- 応答は `"Cursor position: (x, y)"`。すでに実スクリーン座標であるためスケール変換は不要。

## 24. CaretInfo

フォーカス中のテキスト要素からキャレット位置または選択テキスト（最大 200 文字）を返す。パラメータなし。

- UI Automation の `TextPattern` を使う。フォーカス要素が `TextPattern` 非対応、または選択範囲を返さない場合はエラー（`isError`）を返す。

---

## 環境変数

| 環境変数 | 説明 |
|---|---|
| `WINDOWS_MCP_BACKGROUND` | 背面モード制御。未設定時は呼び出しごとの `headed=true` のみ入力許可。`1`/`true`/`on` で `headed=true` も拒否、`0`/`false`/`off` で常に入力許可 |
| `WINDOWS_MCP_SCREENSHOT_SCALE` | スクリーンショット・録画に追加適用する縮小倍率。既定 `1.0`、`0.1`〜`1.0` にクランプ |
| `WINDOWS_MCP_SCREENSHOT_BACKEND` | 画面キャプチャバックエンド: `auto`（既定。GDI を先に試し失敗時に DXGI へフォールバック）/ `gdi` / `dxgi` |
| `WINDOWS_MCP_PROFILE_SNAPSHOT` | `1`/`true`/`yes`/`on` で `Snapshot` のステージ別タイミングを stderr へ出力 |
| `WINDOWS_MCP_INPUT_SETTLE_MS` | 入力操作後の待機時間（ms）。既定 `20`、`0`〜`5000` にクランプ |
| `WINDOWS_MCP_CLICK_HOLD_MS` | クリック時のボタン押下時間（ms）。既定 `15`、`0`〜`1000` にクランプ |
| `WINDOWS_MCP_INPUT_OVERLAY` | `0`/`false`/`off` で実入力中に表示する赤い枠線オーバーレイを無効化（キャプチャ対象からは除外） |
| `WINDOWS_MCP_SESSION_BADGE` | `0`/`false`/`off` で操作中ウィンドウ上端（または画面右下）に表示するセッションバッジを無効化（操作後 15 秒で消灯、キャプチャ対象からは除外） |
| `WINDOWS_MCP_SESSION_LABEL` | セッションバッジと監査ログに出すラベル名。既定は起動ディレクトリ名とセッション id（または PID）の先頭 |
| `WINDOWS_MCP_DISABLED_TOOLS` | 無効化するツール名のカンマ区切りリスト（大小文字無視） |
| `WINDOWS_MCP_AUDIT_LOG` | JSONL 形式の監査ログ出力先パス（タイムスタンプ、セッションラベル、ツール名、成否、所要時間 `duration_ms` を記録） |
| `WINDOWS_MCP_ALLOW_SENSITIVE_FILES` | `1` を設定すると `FileSystem` での機密ファイル名へのアクセスを許可 |

---

## Snapshot 性能設計

- UIA の `IUIAutomation` を COM から直接呼び出す。`CacheRequest` に必要なプロパティとパターンを登録する。通常のウィンドウは子要素を階層ごとに読み取り、制限時間に達したら取得済みの要素を返す。ブラウザーの DOM は `ElementFromHandleBuildCache` で一括取得し、キャッシュから子要素を読み取れない場合は `FindAllBuildCache` で読み直す。
- 通常操作は `foreground` または明示 `window` のみ走査し、全ウィンドウ走査は `scope=all` の発見用途に限定する。全ウィンドウ走査の背景要素はリトライせず、すべての走査は共有期限を超えない。
- `WINDOWS_MCP_PROFILE_SNAPSHOT=1` で window enumeration、UIA、image、total の各時間を stderr へ出力する。4K 画像処理は release プロファイルで測定・運用する。
- UI 操作後の同期には固定秒数の `Wait` より `WaitFor` や `InvokeElement` の `wait_for` を優先する。`InvokeElement` は待機で報告対象のウィンドウを読み取れた場合、その結果を操作後の報告に再利用する。
- 走査対象ウィンドウは最大 8 スレッドで並列に走査する（各スレッドが自前の MTA と UIA オブジェクトを持つ）。結果は走査対象の順に後処理する。
- `CacheRequest` は `AutomationElementMode_None` とし、キャッシュ値のみを読む。`Value` もキャッシュして 200 文字に切り詰めて保持する。`ClickablePoint` もキャッシュから読み、要素ごとの `GetClickablePoint` 往復はしない。
- COM の一時失敗には指数バックオフ（0.5s, 1s, 2s、最大 3 回）でリトライする。

## 保全・検証契約

- MCP からの入力操作は操作全体を直列化する。バッチのラベル対象は実行直前にも再検証し、失敗時は完了件数を返す。
- 同期のシステム操作は blocking pool で実行する。
- `FileSystem` の `copy`/`move` は同一実体・ハードリンク別名・親子パスを拒否する。上書き `copy` は一時領域で完成してから置換し、ディレクトリ `move` は置換失敗時に元の移動先を復元する。
- `FileSystem` の `write`/`edit` は表現不能文字を拒否する。`edit` は不正バイトを拒否し、元の BOM と BOM が指定するエンコーディングを保持する。
- `FileSystem` の `list`/`search` は走査 100,000 件を上限とし、配下の読取失敗・走査打切りを表示する。再帰 `list` の `show_hidden=false` はドットディレクトリ配下へ降りない。`content_pattern` 検索は機密ファイル、10 MiB 超、読取不能のファイルをスキップして件数を表示し、マッチ行は 1,000 文字まで返す。
- 長文ペーストはテキスト形式だけのクリップボードで使う。外部で変更されたクリップボードは復元で上書きしない。部分到達は再送せずエラー、確認不能は警告付き応答とする。
- `Scrape` の HTTP 本文は最大 5 MiB とする。DOM 応答は前景ウィンドウ由来であり、要求 URL は未検証と表示する。

# コマンドリファレンス

## 一覧

| コマンド | 実行するPC | 内容 |
|---|---|---|
| `blugit host <bareリポジトリ> [--channel <番号>]` | <Role who="host" /> | リポジトリの共有を始める。Ctrl+Cで停止 |
| `blugit join <接続コード> <登録名>` | <Role who="guest" /> | ホストに端末を登録し、登録名で接続先を保存する |
| `blugit list` | <Role who="guest" /> | 登録済みの登録名とホストを一覧する |
| `blugit forget <登録名>` | <Role who="guest" /> | 登録名と、保存したホストの鍵をこのPCから削除する |
| `blugit peers <bareリポジトリ>` | <Role who="host" /> | 登録済みの端末を一覧する |
| `blugit revoke <bareリポジトリ> <端末ID>` | <Role who="host" /> | 端末のアクセス許可を取り消す |
| `blugit device [--name <端末名>]` | 両方 | この端末の名前・ID・保存先を表示する。`--name` で名前を変更 |
| `git clone blugit://<登録名>` | <Role who="guest" /> | 登録したホストから clone する。以後の push／pull も同じ接続先を使う |

`[ ]` で囲んだ部分は、省略できます。各コマンドの詳しい使い方は、`blugit <コマンド> --help` でも確かめられます。

## blugit host

<AnnotatedCommand
  who="host"
  command="blugit host {<bareリポジトリ>} {[--channel <番号>]}"
  :notes="[
    ['bareリポジトリ', '共有する bare リポジトリの場所です。同時に共有できるのは1つだけです'],
    ['--channel（省略可）', '接続口の番号を 1〜30 で固定します。省略すると、空いている番号が自動で選ばれます'],
  ]"
/>

Ctrl+C を1回押すと、実行中の転送が終わるのを待ってから止まります。もう一度押すと、すぐに止まります。→ [講座：共有を止める](/guide/#daily)

## blugit join

<AnnotatedCommand
  who="guest"
  command="blugit join {<接続コード>} {<登録名>}"
  :notes="[
    ['接続コード', 'ホストの画面に表示された12文字です。ハイフンは省略でき、大文字・小文字は区別しません'],
    ['登録名', 'このPCでの接続先の名前です。英数字・-・_ で32文字まで、先頭は英数字。git clone blugit://登録名 として使います'],
  ]"
/>

ゲストは `Waiting for approval` の表示が出たらそのまま待ちます。ホストが申請した相手を確認し、`y` を入力して Enter を押すと登録が進みます。→ [講座：登録を申請する](/guide/#join)

## blugit list

<AnnotatedCommand
  who="guest"
  command="blugit list"
/>

1行に1つずつ、`blugit://登録名` とホストの端末名・IDを表示します。

## blugit forget

<AnnotatedCommand
  who="guest"
  command="blugit forget {<登録名>}"
  :notes="[
    ['登録名', '削除する登録名です。blugit list で確かめられます'],
  ]"
/>

このPCに保存した登録名とホストの鍵を削除します。同じ登録名を別のリポジトリに使いたいときや、ホストの鍵が作り直されたときに使います。
作業フォルダは消えません。同じ登録名で `blugit join` し直せば、そのまま使えます。ホスト側の許可は残るので、取り消すときはホストで `blugit revoke` を実行します。

## blugit peers

<AnnotatedCommand
  who="host"
  command="blugit peers {<bareリポジトリ>}"
  :notes="[
    ['bareリポジトリ', '登録済みの端末を見たいリポジトリの場所です'],
  ]"
/>

1行に1台ずつ、端末IDと端末名を表示します。→ [講座：登録した端末を管理する](/guide/#devices)

## blugit revoke

<AnnotatedCommand
  who="host"
  command="blugit revoke {<bareリポジトリ>} {<端末ID>}"
  :notes="[
    ['bareリポジトリ', 'アクセスを取り消すリポジトリの場所です'],
    ['端末ID', 'blugit peers に出る64桁の端末ID、またはその先頭8桁以上です'],
  ]"
/>

→ [講座：登録した端末を管理する](/guide/#devices)

## blugit device

<AnnotatedCommand
  command="blugit device {[--name <端末名>]}"
  :notes="[
    ['--name（省略可）', 'この端末の名前を変えます。登録を申請したときに、相手の画面に表示される名前です'],
  ]"
/>

`--name` を付けなければ、端末名・端末ID・保存先を表示するだけです。→ [鍵と登録情報の保存先](#鍵と登録情報の保存先)

## git clone blugit://

<AnnotatedCommand
  who="guest"
  command="git clone {blugit://}{<登録名>} {[<作業フォルダ>]}"
  :notes="[
    ['blugit://', 'blugit を通して接続する、という印です'],
    ['登録名', 'blugit join で決めた登録名です'],
    ['作業フォルダ（省略可）', '作られる作業フォルダの名前です'],
  ]"
/>

clone した後の commit・push・pull は、ふつうのGitと同じです。AI に頼んでもかまいません。→ [Git講座](../git/)

## 共通

| 指定 | 内容 |
|---|---|
| `blugit --help` | 使い方の一覧を表示する |
| `blugit --version` | バージョンを表示する |
| 環境変数 `BLUGIT_HOME` | 鍵と登録情報の保存先を変える |

## 鍵と登録情報の保存先

blugit は、端末の鍵と登録情報を次の場所に保存します。`blugit device` でも確かめられます。

| OS | 保存先 |
|---|---|
| Windows | `C:\Users\<ユーザー名>\AppData\Local\blugit\v2` |
| macOS | `~/Library/Application Support/blugit/v2` |
| Linux | `~/.local/share/blugit/v2` |

::: danger 保存先は人に渡さない
保存先には、この端末の**秘密鍵**が入っています。人に渡したり、Gitのリポジトリに追加したりしないでください。
保存先を消すと端末の鍵も消えるので、それまでの登録はすべて使えなくなり、登録し直しが必要になります。
:::

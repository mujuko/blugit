# 困ったとき

## 症状から探す

### blugit や git-remote-blugit が見つからない

- ターミナルを一度閉じて、開き直してください。インストール直後は、開き直すまでコマンドが見つからないことがあります。
- それでも見つからなければ、[インストール](./install)のコマンドをもう一度実行してください。

### 接続できない・時間がかかる

- <Role who="host" />で `blugit host` が起動しているか確かめてください。
- 両方のPCで Bluetooth がオンになっているか確かめてください。
- 2台のPCを近づけてみてください。
- macOS では、初回や更新後に Bluetooth の利用許可を求められることがあります。許可しないと接続できません。
- ホストが共有を再開した直後は、ゲストが接続口を探し直すため、最初の接続に時間がかかることがあります（[講座：共有を再開する](/guide/#restart)）。
- 登録を断った直後や権限を取り消した直後は、Bluetooth の接続が一時的に失敗することがあります。`blugit join` は `Trying once more` と表示して自動で1回だけ再試行します。それでも失敗したら、少し待って同じ接続コードで再申請してください。

### 承認を待っている・期限が切れた

ホストは `Allow read/write access` と表示されたら相手を確認し、許可する場合は `y` を入力して Enter を押してください。
180秒で申請は失効します。ゲストは同じ `blugit join` ですぐに再申請できます。
前の申請が入力待ちのまま終了した場合、ホストは `Press Enter to show the new request` の表示に従って Enter で次の申請を表示してください。

### clone や push を断られる

<Role who="guest" />で `SSH public key authentication refused` と表示されたときは、次のどれかです。

- ホストが、別のリポジトリを共有している
- ホストが、この端末のアクセスを取り消した
- この端末が、そのリポジトリに登録されていない

ホストが正しいリポジトリを共有しているか確かめて、それでもだめなら、もう一度 `blugit join` で登録してください。

### 最初の push で `src refspec main does not match any` と表示される

`main` という名前のブランチが、このPCの作業フォルダにまだありません。

- まだ一度も commit していなければ、先に commit してください。
- commit したのに出る場合は、ブランチ名が `master` などになっています。`git branch -M main` で名前を変えてから、もう一度 push してください。

空のリポジトリを clone したときは、ホストと同じブランチ名で始まります。ホストかゲストの blugit が 1.0.3 以前の場合や、Git が古い場合は、このPCの Git の設定で決まります。

### 登録名が見つからない

`git clone blugit://demo` で `name demo is not registered on this device` と表示されたときは、登録名の打ち間違いか、このPCでまだ `blugit join` していないかのどちらかです。

`blugit --state-dir` で保存先を変えて `join` した場合は、Git を使うターミナルでも環境変数 `BLUGIT_HOME` に同じ保存先を指定してください。登録が終わったときに、そのままコピーして使えるコマンドが表示されます。

## エラーメッセージから探す

blugit のメッセージは英語で表示されます。表示されたメッセージに、次の文が含まれていないか探してください。

### 接続コード・登録名

| メッセージ | 意味と対処 |
|---|---|
| `connection code checksum mismatch; check with the host` | 接続コードの打ち間違いです。ホストの画面を見直して、入力し直してください |
| `connection code must be 12 letters/digits, optionally XXXX-XXXX-XXXX` | 接続コードの文字数が違います。12文字（ハイフンを入れるなら14文字）で入力してください |
| `invalid character in connection code` | 接続コードに使えない文字が入っています。全角になっていないか確かめてください |
| `name must be 1..32 ASCII letters/digits, hyphens or underscores, starting with a letter/digit` | 登録名のルール違反です。英数字・`-`・`_` で32文字まで、先頭は英数字にしてください |
| `name … is already bound to another host` | その登録名は、別のホストの登録ですでに使っています。別の名前にするか、`blugit forget` で前の登録を削除してください |
| `name … is already bound to another repository`<br>`name … is registered to another repository of this host` | その登録名は、別のリポジトリの登録ですでに使っています。別の名前にするか、`blugit forget` で前の登録を削除してください |
| `Cannot read the record of …` | その登録名の記録が壊れています。`blugit forget` で削除してから、`blugit join` し直してください |

### 登録の承認

| メッセージ | 意味と対処 |
|---|---|
| `host declined registration` | ホストが登録を拒否したか、入力できない状態です。ホストに確認してください |
| `host approval expired` | 承認を待つ間に180秒が過ぎました。もう一度申請してください |
| `another registration is pending` | ほかの申請が終わってから申請してください |
| `host key changed` | ホストの鍵が、登録したときと変わっています。OSの入れ直しなどで鍵が作り直されたのか、必ずホスト本人に確かめてください。心当たりがあれば、`blugit forget` で登録名を削除してから `blugit join` し直します。なければ接続を中止してください |

### 共有・接続

| メッセージ | 意味と対処 |
|---|---|
| `Cannot accept connections` | ホストの Bluetooth が使えなくなりました。`blugit host` は起動したままでかまいません。Bluetooth をオンに戻すと、自動で共有を再開します |
| `Cannot read the record of device …` | その端末の登録記録が壊れています。その端末だけ接続できません。`blugit revoke` に表示されたIDを指定して記録を消し、ゲストで `blugit join` し直してください |
| `host requires a bare repository` | 普段の作業フォルダは、そのままでは共有できません。メッセージに表示された `git clone --bare` のコマンドで共有用のコピーを作り、そちらを `blugit host` に指定してください |
| `cannot open repository …` | 指定した場所が見つかりません。場所を確かめるか、[講座：ホスト①](/guide/#host)の手順で新しく作ってください |
| `Git cannot use … as a repository` | Git がその場所をリポジトリとして読めません。続けて表示される Git のメッセージを確かめてください |
| `this is a copy of …` | 共有中のリポジトリのコピーです。登録した端末は、表示された元のリポジトリで管理してください |
| `another blugit process holds …` | このPCで、すでに別の `blugit host` が動いています。先にそちらを止めてください |
| `bind RFCOMM channel; omit --channel for automatic allocation` | `--channel` で指定した番号が使用中です。別の番号にするか、`--channel` を外してください |
| `Bluetooth is not available on this device` | このPCの Bluetooth が使えません。Bluetooth をオンにし、OS の利用許可も確かめてください |
| `Bluetooth is switched off` | Bluetooth がオフになっています（Linux）。オンにしてください |
| `connect to BlueZ; is bluetoothd running?` | Bluetooth のサービスが動いていません（Linux）。BlueZ が入っていて、起動しているか確かめてください |
| `Bluetooth connection failed; check the host address and channel` | ホストにつながりませんでした。ホストが共有中か、Bluetooth がオンか、距離が離れすぎていないか確かめてください |
| `waiting for another blugit operation with this host to finish` | 同じホストとの別の操作が終わるのを待っています。終わると自動で続きます。10分待っても終わらなければエラーになるので、先の操作が終わってからやり直してください |
| `still connecting to the host`<br>`still looking for the registered repository` | 接続に時間がかかっているだけで、エラーではありません。そのままお待ちください |
| `the host did not answer` | ホストの PC が応答しません。電源と Bluetooth が入っていて、近くにあるか確かめてください |
| `the host refused this channel` | ホストの PC には届きましたが、その接続口では共有していません。ホストが `blugit host` を実行しているか、接続コードが新しいものか確かめてください |
| `the host stopped responding for 5 minutes` | 通信が途中で止まったため終了しました。PC を近づけ、ホストが共有中かを確かめて、同じ Git の操作をやり直してください |
| `connected, but could not save the host's new channel` | 操作は成功しています。新しい接続口の番号を保存できなかったので、次の接続でも探し直します。続くようなら、保存先に書き込めるか確かめてください |
| `SSH public key authentication refused` | 登録が無効です。[clone や push を断られる](#clone-や-push-を断られる)を見てください |
| `repository not registered; run blugit join first` | その登録名は、このPCに登録されていません |
| `Connection limit reached; try again later` | ホストへの同時接続が上限（16件）に達しています（ホストの画面に表示）。少し待ってからやり直してください |

ここにない問題や、直らない問題は、[GitHub の Issue](https://github.com/mujuko/blugit/issues) で知らせてください。

# PX-S1UD の WinUSB／BonDriver 対応

対象は PLEX PX-S1UD（USB ID `3275:0080`）、地上デジタル放送の1チューナーです。
DriverHost_PX4 が WinUSB で Siano のチップを直接制御するため、libusb の DLL や sianod は不要です。
この版で受信できるのは ISDB-T（地上デジタル）だけで、Linux カーネル版は対象外です。

この対応は nanamitm 氏の px4_drv フォーク（`siano/` 一式、`pxbcud/plain_framer.hpp`、`rtlsdr/protocol.hpp` など）を
移植したものです。Siano の制御は [siano-userland](https://github.com/Khronos31/siano-userland/tree/2f32c2a34665d6ccca39c9362eb786be78351347)
を参考にしており、出典、変更点、ソースと firmware のライセンスは `licenses/siano` にあります。

## 導入

1. 配布物の `Driver` にある証明書の導入手順に従い、デバイスマネージャーから `PX-S1UD.inf` を指定して
   WinUSB ドライバーをインストールします。DriverHost は INF の DeviceInterfaceGUID で機器を探すため、
   Zadig などで WinUSB を導入済みの場合も、この INF で更新が必要です。
2. 利用するアプリと同じビット数の `BonDriver_PX-S1UD.dll` と `BonDriver_PX-S1UD.ini` を、
   DriverHost_PX4.exe と同じフォルダーへ配置します。
3. TVTest などで `BonDriver_PX-S1UD.dll` を選択し、地デジのチャンネルスキャンを行います。

DriverHost_PX4 は全機種で1つのプロセスを共有し、起動時に読んだ `DriverHost_PX4.ini` を使い続けます。
PX-S1UD の定義（`[DeviceDefinition16]`）を追加した直後は、ほかの BonDriver を使うアプリをすべて閉じて
DriverHost_PX4 を終了させてから、PX-S1UD を開きます。

### firmware

地デジ用の firmware `isdbt_rio.inp` は DriverHost_PX4.exe のリソースに組み込んであるため、通常はファイルの配置は不要です。
別の firmware を使う場合は、次の順にファイルを探し、最初に見つかったファイルを組み込みの firmware より優先して使います。

1. `DriverHost_PX4.ini` の `[DeviceDefinition16.Config]` で指定した `FirmwarePath`
2. `DriverHost_PX4.exe` と同じフォルダーの `isdbt_rio.inp`
3. `DriverHost_PX4.exe` の配置先にある `firmware\isdbt_rio.inp`

相対パスは DriverHost_PX4.exe の配置先が基準で、カレントディレクトリーは探しません。
見つかったファイルの内容が不正な場合は、別の候補や組み込みの firmware へ切り替えずに読み込みエラーとなります。
誤ったファイルを気付かないまま使い続けることを避けるためです。

PX-S1UD に内蔵カードリーダーはありません。スクランブル解除を行う構成では、外付けカードリーダーと、
利用するアプリに対応した設定が必要です。

## 受信と終了

選局のたびに USB の受信を止めると、Siano のメッセージの途中から読み直した残りを TS のヘッダーとして解釈することがあります。
そのため、選局中も USB の受信は続けます。前のチャンネルの TS はホストの TS バッファを破棄して捨て、
ロック確定前と選局前に投入した受信要求の TS は、受信の世代の不一致として配信しません。
受信の端数は188バイトの TS パケットへ連結し、Siano の制御ヘッダーは出力から取り除きます。
全 PID の受信を要求し、null パケットと同期後の TEI パケットも残します。

移植元の BonDriver にある `FramedStream`（パイプ内に残った旧世代の TS を BonDriver 側でも除く仕組み）は、この版には入っていません。
選局直後の TS は、ほかの機種と同じく BonDriver の選局時のパージで捨てられます。

制御のタイムアウト、通信異常、配信バッファのあふれはログへ記録され、受信は失敗状態に移ります。
要求と応答の対応を保証できない状態から自動では復旧しないため、BonDriver を開き直す必要があります。
CNR は firmware の SNR（dB）を変換した値で、統計を提供しない旧 firmware では0です。

### ドロップ調査用ログ

`DriverHost_PX4.ini` の `[DriverHost_PX4]` で `DebugLog=true` にすると、USB から受け取った TS を
ホストの TS バッファへ書く直前（`stage=siano_usb_input`）で、TS を変更せずに連続性を記録します。

- `TS anomaly` 行には、採取時刻 `observed_at`、PID、異常の種別（`cc_jump`、`same_cc_changed`、`duplicate_run`、
  `adaptation_cc`、`tei`、`sync`、`malformed`）、前・期待・実際の CC が記録されます。
- `TS diagnostics` 行は10秒ごとと、パージ・終了時の集計です。
- 異常を検出すると、`TS transfer` 行に前後の USB 転送の記録が出力されます。転送単位の欠落か、転送内の欠落かを区別する材料になります。

ログの書込みが受信を妨げないよう、診断は固定長のキューを経由して専用スレッドが書き、満杯の場合は待たずに `queue_dropped` へ件数を残します。
この値が0でない区間は診断自体に欠けがあるため、異常のログがないことだけでは正常と判断できません。

受信品質の `PX-S1UD: signal errors` 行と `PX-S1UD: signal summary` 行は、アプリが信号レベルを取得したときの既存の統計要求から記録されるため、
TS と同じ USB 経路の制御転送は増えません。

## 検証範囲

自動試験として、`siano_frontend_test`（firmware の転送と再読み込み、選局、統計、split フレーム、TS の端数、旧世代の遅延完了）と
`siano_session_test`（firmware の切り替え、旧世代のスキップ、ロックの判定）を `build.ps1` から x86／x64 で実行します。

移植元で記録されている実機試験の結果は、この版の検証結果には含まれません。

この版での実機確認は次の範囲です。Windows 11 x64 に PX-S1UD 1台（WinUSB、firmware 8.1）だけを接続し、
ほかの機種と DriverHost を動かさない状態で、x64 の `BonDriver_PX-S1UD.dll` を読み込む掃引ツール
（`tests/isdbc_freq_sweep.cpp`）から 13〜62ch を順に選局し、各チャンネルで3秒受信しました。
TS の検査には DriverHost の `DebugLog=true` による `siano_usb_input` の診断を使っています。

| 項目 | 結果 |
| --- | --- |
| ロックしたチャンネル | 12（13、14、15、18、19、20、29、30、33、35、36、37ch） |
| 選局からロックまで | 1,483〜1,890 ms |
| CNR | 20〜27 dB |
| 受信パケット | 432,140 |
| 同期／TEI／CC の異常／形式エラー | すべて0 |

ロックしなかったチャンネルは、約5秒の待ち時間の後に失敗として返りました。

PX-S1UD は USB を抜き差しすると ROM のブートローダーへ戻るため、接続直後は firmware の転送が必要です。
firmware のファイルを置かず `FirmwarePath` も指定しない構成で、挿し直した直後に開いて 13ch を5秒受信し、
1,947 ms でロックして 57,360 パケットを同期・TEI・CC の異常なく受信しました。
DriverHost に組み込んだ firmware が転送に使われたことは、この構成で開けたことから判断しています
（転送自体はログに記録されません）。

BonDriver 経由の映像の表示と復号、x86、ほかの機種と DriverHost を共有した状態、長時間受信、
受信中の USB の抜き差しは、まだ確認していません。

## 対象外の機能

移植元には、PX-S1UD の IQ を PC 側の helper で復調する J.83B（北米 CATV）の受信があります。
この版には J.83B の受信系統の定義と選局の要求までが含まれますが、`System` の `J.83B` の解析、helper、J.83B 用の firmware は含まれないため、
J.83B は使えません。

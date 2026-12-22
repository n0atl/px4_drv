# PX-S1UD の WinUSB／BonDriver 対応

対象は PLEX PX-S1UD（USB ID `3275:0080`）、地上デジタル放送の1チューナーです。
DriverHost_PX4 が WinUSB で Siano のチップを直接制御するため、libusb の DLL や sianod は不要です。
地上デジタル（ISDB-T）は、チップで復調して受信します。
J.83B と ISDB-C は、PC 側で復調する実験的な対応です（[J.83B と ISDB-C（実験的）](#j83b-と-isdb-c実験的)）。
Linux カーネル版は対象外です。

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
全 PID の受信を要求し、同期後の TEI パケットも残します。
null パケット（PID 0x1FFF）は、`DriverHost_PX4.ini` の `[DeviceDefinition16.Config]` の `DiscardNullPackets` が `true`
（配布用の INI の既定）のとき、最終の出力から除きます。地デジの TS はもともと null パケットがほとんどなく（13ch で約 16.9 Mbps）、
主に ISDB-C で TSMF の TS を選び出した後の null パケットを除くための設定です。
`DiscardTsmfHeaderPackets` が `true` のときは、ISDB-C の出力から TSMF のヘッダ（PID 0x002F）も除きます。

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

## J.83B と ISDB-C（実験的）

移植元（nanamitm/px4_drv）と同じく、PX-S1UD の IQ を PC 側の helper（`winusb/tools/msi2500_frontend`、GPL-3.0）で復調して、
J.83B（北米 CATV）と ISDB-C（日本の CATV のトランスモジュレーション、J.83 Annex C）を受信できます。
IQ を送出する firmware は `fwtool/s1ud` からビルドします（GPL-2.0-only、`fwtool/s1ud/README.md`）。
helper と firmware は配布物に含まれないため、自分でビルドして配置し、`DriverHost_PX4.ini` と
`BonDriver_PX-S1UD.ini` のコメントにある設定を有効にします。

ISDB-C は、ChSet の変調の指定がない場合、ほかの機種と同じく 64QAM、256QAM の順に試します。
TSMF の TS の選別は DriverHost の共通の処理で行うため、PX-MLT と同じ ChSet の書式（TSMF の TS 番号を含む）が使えます。

ChSet は PX-S1UD 用の `BonDriver_PX-S1UD-C.ChSet.txt` を使います。PX-MLT 向けの `BonDriver_PX4-C.ChSet.txt` と同じ
CATV・UHF・VHF の 113 チャンネルで、次の点が違います。

- 周波数補正を 0 にしています。`BonDriver_PX4-C.ChSet.txt` の補正値（−200〜−925 kHz）は PX-MLT の局部発振のずれに合わせた値で、
  PX-S1UD では補正なしで受信できました。
- 変調方式を 64QAM に固定しています。PX-S1UD は 256QAM をほとんど受信できず、自動にすると受信できないチャンネルごとに
  256QAM も試すため、スキャンが遅くなります。

- どの行も TSMF の TS 番号 0 を指定しています。TSMF の搬送波からは最初の TS だけを選び出すため、TSMF の空きスロットの
  null パケットとヘッダは出力しません。TSMF でない搬送波は、TS 番号 0 の選局でヘッダが 8 フレーム分（424 パケット）
  来なければ、DriverHost がそのまま出力します（この動きは機種によらず、PX-MLT でも同じです）。

TSMF の中に TS が複数ある搬送波で 2 つ目以降を見るには、第 8 項目を 1 以降にした行を足してください。

### firmware の移植元からの変更

この版の firmware は、移植元から次の点を変えています。移植元の値のままでは、手元の PX-S1UD で CATV を受信できなかったためです。

- **I と Q の直流の補正**：送出中に I と Q の平均を測り、補正のレジスター（0x85201c）を動かします。
  移植元は補正値を固定で書くため、利得を上げると Q の直流のずれで飽和しました。
- **360 MHz 未満の入力の選択**：移植元の値（VHF 側の入力）では、179〜357 MHz のどこにも信号が来ませんでした。
  UHF 側の入力にして 0x852040 のビット 6 を立て、ビット 7 を落とすと受信できました。
  移植元の作者の個体では VHF 側の入力で受信できていたため、個体（基板）の違いの可能性があります。
- **AGC の利得の段列**：同じ振幅でも RF 側の利得を上げた組み合わせのほうが MER が高かったため、
  360 MHz の上下で振幅が単調に増える組み合わせを実機で選び直しました。

### 受信の確認（2026-12-20、長崎の CATV、1 台の PX-S1UD）

BonDriver 経由（`isdbc_freq_sweep`、x64）で、TSMF の TS 0 を変調の自動選択で選局しました。

| 周波数 | 変調 | 選局 | 受信 | TEI | CNR |
|---|---|---|---|---|---|
| 405 MHz（C53） | 64QAM | 1.3 秒 | 60 秒で 702,464 パケット | 0 | 26.9 dB |
| 297 MHz | 64QAM | 0.3 秒 | 60 秒で 1,029,120 パケット | 0 | 26.9 dB |
| 441 MHz | 64QAM | 0.3 秒 | 5 秒で 80,896 パケット | 0 | 29.7 dB |

405 MHz の TS は、PX-MLT5PE で同じ搬送波を受信した TS と、TSMF のヘッダー、TS ID（0x4010）、NIT、PID の構成が一致しました。

- チップは、ホストの読み取りが送信枠の時間（約 7.4 ms）より長く止まると、送信枠 1 周分（12 ブロック）をまとめて落とします。
  297 MHz では 60 秒に 1 回程度起き、そのたびに数 ms 分の TS が欠けます（連続カウンターの飛びが 1 分あたり 10〜20 回）。
  helper はこの欠落を消失で埋めて復調を続けますが、続けて落ちた場合などは復調器を作り直します。
- 外来の雑音とみられる 10 ms 程度の乱れでは、RS で訂正できないブロックが数十出ます。
  以前は、この乱れの中で欠落の長さを取り違えてシンボルがずれ、同期を取り直すことがありました（2026-12-20 に修正）。
- IQ を記録する診断（`MSI2500_S1UD_DUMP`）は、書き込み先のディスクが遅いと helper が止まり、数秒分のブロックを取りこぼします。
- 256QAM（BS 4K のトランスモジュレーション、173〜207 MHz）は受信できませんでした。
  帯域の隣のチャンネルとの境目の雑音が 300 MHz 前後より約 10 dB 高く、MER が 18〜22 dB にとどまります。
- 357 MHz と 363 MHz の 64QAM は、MER が約 21 dB で訂正できない誤りが多く残りました。
- 150 MHz 未満、映像の表示（TVTest）、x86、長時間の受信は、まだ確認していません。

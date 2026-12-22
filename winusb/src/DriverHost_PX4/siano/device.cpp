// SPDX-License-Identifier: GPL-2.0-only
#include "device.hpp"
#include "frontend.hpp"
#include "capture_gate.hpp"
#include "firmware_path.hpp"
#include "iq_helper.hpp"
#include "session.hpp"
#include "ts_diagnostic_log.hpp"
#include "../stream_overflow.hpp"
#include "../winusb_io.hpp"
#include "msg.h"
#include "util.hpp"
#include "../resource.h"
#include <algorithm>
#include <array>
#include <chrono>
#include <condition_variable>
#include <cstring>
#include <filesystem>
#include <fstream>
#include <thread>

namespace px4::siano {
namespace {
using Clock=std::chrono::steady_clock;
using winusb::CancelUsbRequests;
using winusb::PendingIo;
using winusb::WinUsbHandles;
// 上流 Windows と同じ 32 x 16 KiB。制御応答と TS は同じ bulk IN を通る。
constexpr std::size_t TransferSize=16384, TransferCount=32;
struct WriteRequest {
    WriteRequest(const std::shared_ptr<WinUsbHandles>& handles, const std::uint8_t* data, std::size_t size)
        : handles(handles), data(data,data+size) {}
    void CancelAll() noexcept { io.Cancel(handles->file); }
    bool WaitUntil(Clock::time_point deadline) noexcept { return io.WaitUntil(deadline); }
    std::shared_ptr<WinUsbHandles> handles;
    PendingIo io;
    std::vector<std::uint8_t> data;
};
int UsbError(DWORD e)
{
    if (e==ERROR_DEVICE_NOT_CONNECTED || e==ERROR_OPERATION_ABORTED || e==ERROR_INVALID_HANDLE) return -ECANCELED;
    if (e==ERROR_TIMEOUT || e==ERROR_SEM_TIMEOUT) return -ETIMEDOUT;
    return -EIO;
}
std::filesystem::path HostDirectory()
{
    std::array<wchar_t,32768> path{};
    auto n=GetModuleFileNameW(nullptr,path.data(),static_cast<DWORD>(path.size()));
    if (!n || n==path.size()) throw DeviceError("PX-S1UD: cannot resolve DriverHost directory");
    return std::filesystem::path(path.data()).parent_path();
}
int ReadFirmwareFile(const std::filesystem::path& path,std::vector<std::uint8_t>& firmware)
{
    std::ifstream f(path,std::ios::binary|std::ios::ate);
    if (!f) return -ENOENT;
    auto n=f.tellg();
    if (n<=0 || n>4*1024*1024) return -EBADMSG;
    firmware.resize(static_cast<std::size_t>(n)); f.seekg(0);
    return f.read(reinterpret_cast<char*>(firmware.data()),n) ? 0 : -EIO;
}
// DriverHost_PX4.exe に組み込んだ地デジ用 firmware を複製する。
// 内容は build 時に pkg/DriverHost_PX4/firmware/isdbt_rio.inp から取り込み、SHA-256 を tools/package_siano.py で固定している
int ReadEmbeddedFirmware(std::vector<std::uint8_t>& firmware)
{
    const HMODULE module=GetModuleHandleW(nullptr);
    const HRSRC resource=FindResourceW(module,MAKEINTRESOURCEW(IDR_SIANO_ISDBT_FIRMWARE),MAKEINTRESOURCEW(10));
    if (!resource) return -ENOENT;
    const DWORD size=SizeofResource(module,resource);
    const HGLOBAL handle=LoadResource(module,resource);
    const void* data=handle ? LockResource(handle) : nullptr;
    if (!data || !size) return -EIO;
    const auto* bytes=static_cast<const std::uint8_t*>(data);
    firmware.assign(bytes,bytes+size);
    return 0;
}
}
// USB の転送と待機、配信のバッファー、firmware のファイルの探索を受け持ち、制御の順序は Session (session.cpp) が持つ。
class Receiver final : public ReceiverBase, private SessionPort {
public:
    // J.83B は、利用者が用意した IQ を送出する firmware と helper を指定したときだけ受け付ける
    struct J83bConfig {std::filesystem::path firmware,helper,log;};
    // 最終の出力から null パケットと ISDB-C の TSMF のヘッダを除くか (INI の DiscardNullPackets と
    // DiscardTsmfHeaderPackets。PX-MLT と同じく、TSMF の TS を選び出した後に除く)
    struct OutputConfig {bool discard_null=false,discard_tsmf_header=false;};
    Receiver(std::shared_ptr<WinUsbHandles> handles,HANDLE removed,UCHAR in,std::size_t alignment,
             const std::filesystem::path& directory,const std::filesystem::path& firmware,const J83bConfig* j83b,
             OutputConfig output)
        : ReceiverBase(0),handles_(std::move(handles)),usb_(handles_->usb),removed_(removed),in_(in),alignment_(alignment),
          host_directory_(directory),firmware_(firmware),output_(output),
          session_(*this,j83b ? &iq_helper_ : nullptr,static_cast<unsigned>(TransferCount))
    {
        if (j83b) {j83b_=*j83b;iq_helper_.Configure(j83b_.helper.wstring(),j83b_.log.wstring());}
    }
    ~Receiver() override
    {
        // ReceiverManager が貸し出した生ポインターの Close 完了まで寿命を保持する。
        std::unique_lock<std::mutex> lock(mutex_);
        closed_.wait(lock,[this]{return !open_;});
        StopWorker();
    }
    void Disconnected()
    {
        stream_buf_->StopRequest();
        session_.Interrupt();
    }
    int Open() override
    {
        std::lock_guard<std::mutex> lock(mutex_);
        if (open_) return -EBUSY;
        const int ret=session_.Open();
        if (ret) return ret;
        open_=true; capturing_=false; cnr_=0;
        return 0;
    }
    void Close() override
    {
        std::lock_guard<std::mutex> lock(mutex_);
        if (!open_) return;
        session_.Close();
        stream_buf_->Stop(); StopWorker(); open_=false; closed_.notify_all();
    }
    int SetLnbVoltage(std::int32_t voltage) override { return voltage ? -ENOSYS : 0; }
    int SetCapture(bool capture) override
    {
        std::lock_guard<std::mutex> lock(mutex_);
        if (!open_) return -EINVAL;
        if (Removed()) return -ECANCELED;
        if (capture==capturing_) return capture ? -EALREADY : 0;
        if (capture) {
            if (!stream_buf_->Alloc(188*8192)) return -ENOMEM;
            stream_buf_->SetThresholdSize(188*32);
            stream_buf_->SetDiscardNullPacketsOnOutput(output_.discard_null);
            stream_buf_->Start(); capturing_=true;
            return session_.SetCapture(true);
        }
        capturing_=false;
        const int ret=session_.SetCapture(false);
        stream_buf_->Stop();
        return ret;
    }
    int CheckLock(bool& locked) override
    {
        std::lock_guard<std::mutex> lock(mutex_);
        locked=false;
        if (!open_) return -EINVAL;
        return session_.CheckLock(locked,cnr_);
    }
    int ReadStat(command::StatType type,std::int32_t& value) override
    {
        bool locked=false;
        int ret=CheckLock(locked);
        if (ret) return ret;
        std::lock_guard<std::mutex> lock(mutex_);
        value=0;
        if (type!=command::StatType::CNR) return -ENOSYS;
        value=locked ? cnr_ : 0; return 0;
    }
protected:
    int SetFrequency() override
    {
        std::lock_guard<std::mutex> lock(mutex_);
        if (!open_) return -EINVAL;
        if (params_.bandwidth && params_.bandwidth!=6) return -EINVAL;
        // TSMF のヘッダは TS の選び出しに使った後の最終の出力で除く (地デジと J.83B には適用しない)
        stream_buf_->SetDiscardTsmfHeaderPacketsOnIsdbCOutput(params_.system==SystemType::ISDB_C && output_.discard_tsmf_header);
        Session::System system;
        switch (params_.system) {
        case SystemType::ISDB_T: system=Session::System::Isdbt; break;
        case SystemType::J83B: system=Session::System::J83b; break;
        case SystemType::ISDB_C:
            // ISDB-C (J.83 Annex C) は J.83B と同じ IQ の経路で受け、helper の方式を変調で選ぶ。
            // 変調の 0 (自動) は ReceiverBase::Tune が 64QAM、256QAM の順に置き換えてから呼ぶ。
            // シンボルレートは helper が 5.274 Msps に固定しているため、それ以外は受け付けない
            if (params_.symbol_rate && params_.symbol_rate!=5274) return -EINVAL;
            if (params_.modulation==64) system=Session::System::J83c64;
            else if (params_.modulation==256) system=Session::System::J83c256;
            else return -EINVAL;
            break;
        default: return -EINVAL;
        }
        return session_.Tune(system,params_.freq);
    }
    int SetStreamId() override { return 0; }
private:
    struct Read {
        PendingIo io;
        std::array<std::uint8_t,TransferSize> data{};
        std::uint64_t generation=0;
    };
    using Reads=std::array<Read,TransferCount>;
    struct ReadBatch {
        explicit ReadBatch(const std::shared_ptr<WinUsbHandles>& handles) : handles(handles) {}
        void CancelAll() noexcept
        {
            for (auto& read:reads) read.io.Cancel(handles->file);
        }
        bool WaitUntil(Clock::time_point deadline) noexcept
        {
            return std::all_of(reads.begin(),reads.end(),[deadline](Read& read) {return read.io.WaitUntil(deadline);});
        }
        std::shared_ptr<WinUsbHandles> handles;
        Reads reads;
    };
    bool Removed() const override { return WaitForSingleObject(removed_,0)==WAIT_OBJECT_0; }
    int Delay(unsigned ms) override
    {
        return WaitForSingleObject(removed_,ms)==WAIT_TIMEOUT ? 0 : -ECANCELED;
    }
    int Send(const std::uint8_t* data,std::size_t size,Clock::time_point deadline) override
    {
        if (Removed()) return -ECANCELED;
        if (!handles_->Ready()) return -EIO;
        const auto left=deadline-Clock::now();
        if (left<=Clock::duration::zero()) return -ETIMEDOUT;
        std::unique_ptr<WriteRequest> request;
        try { request=std::make_unique<WriteRequest>(handles_,data,size); }
        catch (const std::bad_alloc&) { return -ENOMEM; }
        auto& io=request->io;
        auto& op=io.operation;
        op.hEvent=CreateEventW(nullptr,TRUE,FALSE,nullptr);
        if (!op.hEvent) return -ENOMEM;
        ULONG bytes=0;
        BOOL ok=WinUsb_WritePipe(usb_,2,request->data.data(),static_cast<ULONG>(size),nullptr,&op);
        DWORD e=ok ? ERROR_SUCCESS : GetLastError();
        io.pending=!ok && e==ERROR_IO_PENDING;
        if (ok || io.pending) {
            HANDLE events[]={removed_,op.hEvent};
            const auto ms=std::chrono::ceil<std::chrono::milliseconds>(deadline-Clock::now()).count();
            const auto result=ok ? WAIT_OBJECT_0+1 : WaitForMultipleObjects(2,events,FALSE,
                static_cast<DWORD>((std::max)(0LL,ms)));
            if (result!=WAIT_OBJECT_0+1) {
                ok=FALSE;
                e=result==WAIT_TIMEOUT ? ERROR_TIMEOUT : result==WAIT_OBJECT_0 ? ERROR_OPERATION_ABORTED : GetLastError();
            } else {
                ok=WinUsb_GetOverlappedResult(usb_,&op,&bytes,FALSE);
                e=ok ? ERROR_SUCCESS : GetLastError();
                if (ok) io.pending=false;
                else io.WaitUntil(Clock::now());
            }
        }
        if (io.pending) CancelUsbRequests(std::move(request));
        const int ret=ok ? (bytes==size ? 0 : -EIO) : UsbError(e);
        if (ret) msg_err("PX-S1UD: USB write failed bytes=%zu ret=%d win32=%lu\n",size,ret,e);
        return ret;
    }
    void Failed(int) override {stream_buf_->StopRequest();}
    // このツリーの配信バッファーには世代番号がないため、ほかの機種の選局と同じく破棄で前の世代の TS を捨てる。
    // 選局前に投入した受信要求の TS は、Session の CaptureGate が世代の不一致として配信しない
    bool AdvanceEpoch() override {return stream_buf_->Purge();}
    int ReadFirmware(FirmwareKind kind,std::vector<std::uint8_t>& firmware) override
    {
        if (kind==FirmwareKind::J83b) {
            // J.83B 用の firmware は J83BFirmwarePath で指定する
            const int ret=ReadFirmwareFile(j83b_.firmware,firmware);
            if (ret) msg_err("PX-S1UD: J.83B firmware read failed ret=%d firmware=%ls\n",ret,j83b_.firmware.c_str());
            return ret;
        }
        // 配置変更後の再オープンでも、INI 指定先・EXE 直下・配布用サブフォルダーを再探索する。
        // ファイルを置いた場合はそれを優先し、どこにもない場合は DriverHost に組み込んだ firmware を使う
        const auto path=ResolveFirmwarePath(host_directory_,firmware_);
        int ret=ReadFirmwareFile(path,firmware);
        if (ret==-ENOENT) {
            ret=ReadEmbeddedFirmware(firmware);
            if (ret) {
                msg_err("PX-S1UD: embedded firmware read failed ret=%d\n",ret);
                for (const auto& candidate:FirmwareCandidates(host_directory_,firmware_))
                    msg_warn("PX-S1UD: firmware candidate: %ls\n",candidate.c_str());
            }
        } else if (ret) {
            msg_err("PX-S1UD: firmware read failed ret=%d firmware=%ls\n",ret,path.c_str());
        }
        return ret;
    }
    std::function<void(const std::uint8_t*,std::size_t)> HelperWriter() override
    {
        // 記録は helper の起動ごとに作り、その起動の間だけ helper の読み取りスレッドが使う
        auto overflow=std::make_shared<px4::StreamOverflowLog>("PX-S1UD J.83B");
        // 配信のバッファーは、TSMF の TS の選別と ISDB-C の 64QAM と 256QAM の判定に使う入力の数を、
        // 1 回の書き込みが 1 パケット (188 バイト) の場合だけ扱う。helper はパケットをまとめて返すため、
        // まとめて書くと TSMF の TS が 1 つも出ず、64QAM で受信できても TS がないと判定された。
        // パケットごとに分けて書き、出力の区切りがパケットの途中になった場合は端数を次へ持ち越す
        auto partial=std::make_shared<std::pair<std::array<std::uint8_t,188>,std::size_t>>();
        return [this,overflow,partial](const std::uint8_t* data,std::size_t size) {
            auto& [packet,filled]=*partial;
            while (size) {
                const std::size_t take=(std::min)(size,packet.size()-filled);
                std::memcpy(packet.data()+filled,data,take);
                filled+=take; data+=take; size-=take;
                if (filled<packet.size()) break;
                filled=0;
                std::size_t bytes=packet.size();
                const bool written=stream_buf_->Write(packet.data(),bytes);
                overflow->Record(written,packet.size(),bytes);
            }
            stream_buf_->NotifyWrite();
        };
    }
    // 受信のスレッドの中 (Session::Receive の IQ の処理) からだけ呼ばれる
    unsigned PendingReads() override
    {
        unsigned outstanding=0;
        if (const auto* reads=reads_.load())
            for (const auto& q:*reads)
                if (q.io.pending && WaitForSingleObject(q.io.operation.hEvent,0)!=WAIT_OBJECT_0) ++outstanding;
        return outstanding;
    }
    bool SignalLogEnabled() override {return (msg_get_mode() & (MSG_MODE_LOG_FILE | MSG_MODE_CONSOLE))!=0;}
    int StartReceive() override
    {
        if (Removed()) return -ECANCELED;
        if (worker_.joinable()) return -EALREADY;
        if (!handles_->Ready()) return -EIO;
        stop_=false;
        if (!WinUsb_ResetPipe(usb_,in_) || !WinUsb_ResetPipe(usb_,2) || !WinUsb_FlushPipe(usb_,in_)) {
            msg_err("PX-S1UD: pipe reset/flush failed in=0x%02x win32=%lu\n",in_,GetLastError());
            return -EIO;
        }
        try { worker_=std::thread([this]{Run();}); }
        catch (...) {stop_=true;return -ENOMEM;}
        return 0;
    }
    void StopReceive() override {StopWorker();}
    void StopWorker()
    {
        stop_=true;
        if (worker_.joinable()) worker_.join();
    }
    void Run() noexcept
    {
        // J.83B では同じ PC で IQ の復調が CPU を使い続け、通常の優先度では受信要求の出し直しが最大 64 ms 遅れた。
        // チップの送信枠は約 7 ms 分しかないため、TS の配信スレッドと同じく優先度を上げて読み取りを途切れさせない
        SetThreadPriority(GetCurrentThread(),THREAD_PRIORITY_TIME_CRITICAL);
        try { RunTransfers(); }
        catch (const std::bad_alloc&) { session_.Fail(-ENOMEM);msg_err("PX-S1UD: receive allocation failed\n"); }
        catch (const std::exception& e) { session_.Fail(-EIO);msg_err("PX-S1UD: receive exception: %s\n",e.what()); }
        catch (...) { session_.Fail(-EIO);msg_err("PX-S1UD: unknown receive exception\n"); }
    }
    void RunTransfers()
    {
        // 32要求は x86 の既定スタックを圧迫するためヒープへ確保する。
        auto batch=std::make_unique<ReadBatch>(handles_);
        auto& reads=batch->reads;
        // 例外経路でも全要求に取消を出し、期限を過ぎた要求の回収を委ねる。
        struct Cleanup {
            Receiver& owner; std::unique_ptr<ReadBatch>& batch;
            ~Cleanup() {
                owner.reads_=nullptr;
                CancelUsbRequests(std::move(batch));
            }
        } cleanup{*this,batch};
        TsDiagnosticLog diagnostics("siano_usb_input");
        px4::StreamOverflowLog overflow("PX-S1UD");
        const bool diagnostic_enabled=(msg_get_mode() & (MSG_MODE_LOG_FILE | MSG_MODE_CONSOLE))!=0;
        diagnostics.Enable(diagnostic_enabled);
        diagnostics.SetReadyProbe([](void* context) noexcept {
            const auto& requests=*static_cast<Reads*>(context);
            int ready=0;
            for (const auto& request:requests)
                if (request.io.pending && WaitForSingleObject(request.io.operation.hEvent,0)==WAIT_OBJECT_0) ++ready;
            return ready;
        },&reads);
        TsTransferTracer tracer;
        auto last_submit=Clock::now();
        std::uint64_t last_gap_us=0;
        auto submit=[&](Read& r) {
            if (stop_ || Removed()) return false;
            auto& op=r.io.operation;
            ResetEvent(op.hEvent); r.generation=session_.Ticket();
            const BOOL ok=WinUsb_ReadPipe(usb_,in_,r.data.data(),static_cast<ULONG>(r.data.size()),nullptr,&op);
            const auto e=ok ? ERROR_SUCCESS : GetLastError();
            if (!ok && e!=ERROR_IO_PENDING) {
                session_.Fail(UsbError(e));
                msg_err("PX-S1UD: USB read submission failed endpoint=0x%02x win32=%lu\n",in_,e);
                return false;
            }
            if (diagnostic_enabled) {
                const auto now=Clock::now();
                last_gap_us=static_cast<std::uint64_t>(std::chrono::duration_cast<std::chrono::microseconds>(now-last_submit).count());
                last_submit=now;
            }
            r.io.pending=true;return true;
        };
        for (auto& r:reads) {
            r.io.operation.hEvent=CreateEventW(nullptr,TRUE,FALSE,nullptr);
            if (!r.io.operation.hEvent) {session_.Fail(-ENOMEM);return;}
        }
        reads_=&reads;
        for (auto& r:reads) if (!submit(r)) return;
        std::size_t next=0;
        while (!stop_ && !Removed() && !session_.Error()) {
            auto& r=reads[next];
            auto& op=r.io.operation;
            HANDLE events[]={removed_,op.hEvent};
            auto result=WaitForMultipleObjects(2,events,FALSE,100);
            if (result==WAIT_TIMEOUT) continue;
            if (result!=WAIT_OBJECT_0+1) {
                if (!stop_) {
                    session_.Fail(result==WAIT_OBJECT_0 ? -ECANCELED : -EIO);
                    msg_err("PX-S1UD: USB receive wait failed result=%lu win32=%lu\n",result,GetLastError());
                }
                break;
            }
            ULONG n=0;
            if (!WinUsb_GetOverlappedResult(usb_,&op,&n,FALSE)) {
                const auto e=GetLastError();
                // firmware の読み込み直しで J.83B 用の firmware が ROM へ戻るとき、受信が ERROR_GEN_FAILURE で失敗し、
                // パイプのリセットで残りの要求も取り消される。BonDriver_S1UD.dll と同じく IN をリセットして要求を出し直す。
                // 読み込み直しの間だけ、要求の数の 4 倍までに限る (Session::ReloadRecovery)
                if (!stop_ && (e==ERROR_GEN_FAILURE || e==ERROR_OPERATION_ABORTED) && session_.ReloadRecovery()) {
                    r.io.pending=false;
                    if (e==ERROR_GEN_FAILURE) {
                        msg_warn("PX-S1UD: USB read failed during firmware reload win32=%lu; resetting the IN pipe\n",e);
                        WinUsb_ResetPipe(usb_,in_);
                    }
                    if (!submit(r)) break;
                    next=(next+1)%TransferCount;
                    continue;
                }
                if (!stop_) {
                    session_.Fail(UsbError(e));
                    msg_err("PX-S1UD: USB read completion failed endpoint=0x%02x win32=%lu\n",in_,e);
                }
                break;
            }
            r.io.pending=false;
            // 異常の前後で転送単位の欠落・入替えを判別するため、完了順にメタデータを残す。
            TsTransferTrace* trace=nullptr;
            const auto anomalies=diagnostics.AnomalyCount();
            if (diagnostic_enabled) {
                TsTransferTrace t{};FILETIME ft{};GetSystemTimePreciseAsFileTime(&ft);
                t.completed_at=(static_cast<std::uint64_t>(ft.dwHighDateTime)<<32)|ft.dwLowDateTime;
                t.slot=static_cast<unsigned>(next);t.bytes=n;trace=&tracer.Begin(t);
            }
            const auto received=session_.Receive(r.generation,r.data.data(),n,alignment_,
                [this,&diagnostics,&overflow,&r,&last_submit,&last_gap_us,diagnostic_enabled,trace](const std::uint8_t* data,std::size_t size) {
                    // 異常検出とメタデータだけを記録し、TS 本体と転送条件には触れない。
                    if (diagnostic_enabled) {
                        const auto elapsed=static_cast<std::uint64_t>(std::chrono::duration_cast<std::chrono::microseconds>(Clock::now()-last_submit).count());
                        diagnostics.Context((std::max)(elapsed,last_gap_us));
                        // framer の再同期で捨てたバイトは TS に残らないため、CC 異常と並べて記録する。
                        diagnostics.Source(session_.DiagnosticsInWrite().discarded);
                        diagnostics.Feed(data,size,r.generation);
                        if (trace && size>=188) {
                            const auto* last=data+(size/188-1)*188;
                            trace->packets=static_cast<unsigned>(size/188);
                            trace->first_pid=((data[1]&31)<<8)|data[2];trace->first_cc=data[3]&15;
                            trace->last_pid=((last[1]&31)<<8)|last[2];trace->last_cc=last[3]&15;
                        }
                    }
                    // 配信のバッファーは null パケットの除去を 1 回の書き込みが 1 パケットの場合だけ行うため、
                    // TS をパケットごとに分けて書く (地デジの TS はパケットの境界で揃って届く)
                    while (size) {
                        const std::size_t n=size>=188 ? 188 : size;
                        std::size_t bytes=n;
                        const bool written=stream_buf_->Write(data,bytes);
                        overflow.Record(written,n,bytes);
                        data+=n; size-=n;
                    }
                    stream_buf_->NotifyWrite();
                    return true;
                });
            if (trace && received.parsed) {
                trace->frame_type=received.frame.type;trace->frame_length=received.frame.length;trace->frame_flags=received.frame.flags;
            }
            if (received.error) break;
            if (trace) tracer.End(diagnostics,diagnostics.AnomalyCount()!=anomalies,GetTickCount64());
            if (!submit(r)) break;
            next=(next+1)%TransferCount;
        }
        diagnostics.Reset();
        const auto framer=session_.Diagnostics();
        msg_info("PX-S1UD: RX stopped packets=%llu tei=%llu discarded=%llu malformed=%llu iq_malformed=%llu ret=%d\n",
            static_cast<unsigned long long>(framer.packets),static_cast<unsigned long long>(framer.tei),
            static_cast<unsigned long long>(framer.discarded),static_cast<unsigned long long>(session_.Malformed()),
            static_cast<unsigned long long>(session_.IqMalformed()),session_.Error());
    }
    std::shared_ptr<WinUsbHandles> handles_;
    WINUSB_INTERFACE_HANDLE usb_; HANDLE removed_; UCHAR in_; std::size_t alignment_;
    std::filesystem::path host_directory_,firmware_;
    J83bConfig j83b_;
    const OutputConfig output_;
    // session_ より先に作り、後に壊す (session_ が helper を参照する)
    IqHelper iq_helper_;
    Session session_;
    std::mutex mutex_; std::condition_variable closed_;
    bool open_=false,capturing_=false;
    std::int32_t cnr_=0;
    std::atomic_bool stop_{true};
    // 受信のスレッドが持つ受信要求。IQ の欠落の切り分けで、受信のスレッドの中から数える
    std::atomic<Reads*> reads_{nullptr};
    std::thread worker_;
};

Device::Device(const std::wstring& path,const DeviceDefinition& definition,std::uintptr_t index,ReceiverManager& manager)
    : DeviceBase(path,definition,index,manager,true),index_(index)
{
    removed_=CreateEventW(nullptr,TRUE,FALSE,nullptr);
    if (!removed_) throw DeviceError("PX-S1UD: CreateEventW failed");
}
Device::~Device() {SetAvailability(false);Term();if (removed_) CloseHandle(removed_);}
int Device::Init()
{
    if (usb_dev_.descriptor.idVendor!=0x3275 || usb_dev_.descriptor.idProduct!=0x0080) return -ENODEV;
    // J.83B と ISDB-C は INI の System に書き、J83BFirmwarePath を指定した場合だけ受け付ける。
    // ISDB-C も J.83B と同じ IQ を送出する firmware と helper を使う
    if (device_def_.receivers.size()!=1) return -EINVAL;
    const auto systems=device_def_.receivers[0].systems;
    const auto iq_systems=SystemType::J83B|SystemType::ISDB_C;
    const bool j83b=(systems&iq_systems)!=SystemType::UNSPECIFIED;
    const auto allowed=static_cast<std::uint32_t>(SystemType::ISDB_T|iq_systems);
    if ((systems&SystemType::ISDB_T)!=SystemType::ISDB_T || (static_cast<std::uint32_t>(systems)&~allowed)) return -EINVAL;
    USB_INTERFACE_DESCRIPTOR descriptor{};
    if (!WinUsb_QueryInterfaceSettings(usb_dev_.winusb,0,&descriptor)) return -EIO;
    UCHAR in=0; USHORT packet=0; bool out=false;
    for (UCHAR i=0;i<descriptor.bNumEndpoints;++i) {
        WINUSB_PIPE_INFORMATION pipe{};
        if (!WinUsb_QueryPipe(usb_dev_.winusb,0,i,&pipe)) return -EIO;
        if (pipe.PipeType!=UsbdPipeTypeBulk) continue;
        if (pipe.PipeId&0x80) {if (in) return -ENOSYS;in=pipe.PipeId;packet=pipe.MaximumPacketSize;}
        else if (pipe.PipeId==2) out=true;
    }
    if (!in || !out || packet<=SMS_HEADER_SIZE) return -ENOSYS;
    // RAW_IO は使わず、短い応答で要求を完了させ、過剰分を次要求へ残す。
    BOOL disabled=FALSE;
    if (!WinUsb_SetPipePolicy(usb_dev_.winusb,in,RAW_IO,sizeof(disabled),&disabled) ||
        !WinUsb_SetPipePolicy(usb_dev_.winusb,in,IGNORE_SHORT_PACKETS,sizeof(disabled),&disabled)) return -EIO;
    const auto directory=HostDirectory();
    const std::filesystem::path firmware=device_def_.configs.Get(L"FirmwarePath",L"");
    Receiver::J83bConfig j83b_config{};
    if (j83b) {
        const auto absolute=[&](std::filesystem::path p) {return (p.is_relative() ? directory/p : p).lexically_normal();};
        const std::filesystem::path j83b_firmware=device_def_.configs.Get(L"J83BFirmwarePath",L"");
        if (j83b_firmware.empty()) {msg_err("PX-S1UD: System includes J.83B or ISDB-C but J83BFirmwarePath is not set\n");return -EINVAL;}
        j83b_config.firmware=absolute(j83b_firmware);
        j83b_config.helper=absolute(device_def_.configs.Get(L"HelperPath",L"msi2500\\msi2500_frontend.exe"));
        // ログ名は DriverHost 内の機器番号で区別する (MSi2500 と同じ)
        j83b_config.log=directory/(L"px-s1ud_j83b-"+std::to_wstring(index_)+L".log");
    }
    auto handles=std::make_shared<WinUsbHandles>(usb_dev_.dev,usb_dev_.winusb);
    usb_dev_.dev=INVALID_HANDLE_VALUE;
    usb_dev_.winusb=nullptr;
    // 既定は除かない (配布用の INI では PX-MLT などと同じく true にしている)
    Receiver::OutputConfig output;
    output.discard_null=px4::util::wtob(device_def_.configs.Get(L"DiscardNullPackets",L"false"));
    output.discard_tsmf_header=px4::util::wtob(device_def_.configs.Get(L"DiscardTsmfHeaderPackets",L"false"));
    receiver_=std::make_unique<Receiver>(std::move(handles),removed_,in,packet-SMS_HEADER_SIZE,directory,firmware,
        j83b ? &j83b_config : nullptr,output);
    const auto& def=device_def_.receivers[0];command::ReceiverInfo info{};
    wcscpy_s(info.device_name,device_def_.name.c_str());info.device_guid=device_def_.guid;
    wcscpy_s(info.receiver_name,def.name.c_str());info.receiver_guid=def.guid;
    info.systems=systems;info.index=def.index;
    if (!receiver_manager_.Register(info,receiver_.get())) {receiver_.reset();return -EIO;}
    return 0;
}
void Device::Term()
{
    SetAvailability(false);
    if (receiver_) {receiver_manager_.Unregister(receiver_.get());receiver_.reset();}
}
void Device::SetAvailability(bool available)
{
    if (!available) {SetEvent(removed_);if (receiver_) receiver_->Disconnected();}
}
ReceiverBase* Device::GetReceiver(int id) const
{
    if (id!=0) throw std::out_of_range("PX-S1UD receiver index");return receiver_.get();
}
}

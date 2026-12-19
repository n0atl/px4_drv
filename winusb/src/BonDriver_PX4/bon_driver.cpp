// bon_driver.cpp

#include <algorithm>
#include <cstring>
#include <string>
#include <map>
#include <limits>
#include <stdexcept>

#include <windows.h>
#include <aclapi.h>
#include <shlwapi.h>

#include "bon_driver.hpp"
#include "config.hpp"
#include "chset.hpp"
#include "security_attributes.hpp"
#include "pipe_client.hpp"
#include "command.hpp"
#include "util.hpp"
#include "msg.h"

namespace {

// PX4GetSignalStats() が参照する BonDriver。TVTest などは 1 プロセスで BonDriver を
// 1 つだけ作成するため、最後に作成したインスタンスを対象にする。
// 破棄中のインスタンスを参照しないよう、デストラクタはこのロックを取得して登録を外す。
std::mutex g_signal_stats_mtx;
px4::BonDriver *g_signal_stats_instance = nullptr;

} // namespace

namespace px4 {

BonDriver::BonDriver() noexcept
	: mtx_(),
	driver_host_path_(),
	configs_(),
	name_(),
	systems_(px4::SystemType::UNSPECIFIED),
	chset_(),
	receivers_(),
	lnb_power_(false),
	lnb_power_state_(false),
	isdbc_frequency_offset_khz_(0),
	isdbc_modulation_(0),
	pipe_timeout_(2000),
	tune_timeout_(5000),
	initial_channel_(-1),
	signal_level_stat_(px4::command::StatType::CNR),
	tuned_system_(px4::SystemType::UNSPECIFIED),
	ctrl_client_(nullptr),
	data_pipe_(nullptr),
	open_(FALSE),
	space_(0),
	ch_(0),
	display_error_message_(false),
	stream_mtx_(),
	ioq_(nullptr),
	iorp_(*this),
	current_ofs_(0),
	quit_event_(nullptr)
{

}

BonDriver::~BonDriver()
{
	{
		std::lock_guard<std::mutex> lock(g_signal_stats_mtx);

		if (g_signal_stats_instance == this)
			g_signal_stats_instance = nullptr;
	}

	CloseTuner();
	Term();
}

bool BonDriver::Init()
{
	try {
		const std::wstring &dir_path = px4::util::path::GetDir();
		/* GetFileBase() already contains the module's full path.  Prefixing
		 * dir_path once more produced an invalid path when this DLL was loaded
		 * as dantto4k's inner BonDriver, hiding the useful Init diagnostics. */
		const std::wstring log_path = px4::util::path::GetFileBase() + L".log";

		if (!configs_.Load(px4::util::path::GetFileBase() + L".ini")) {
			msg_err("Init: cannot load configuration\n");
			return false;
		}
		// 既存設定の診断出力は維持し、明示した機種だけ本番用に無効化できる。
		bool log_enabled = true;
		if (configs_.Exists(L"BonDriver"))
			log_enabled = px4::util::wtob(configs_.Get(L"BonDriver").Get(L"DebugLog", L"true"));
		bool log_opened = false;
		if (log_enabled) {
			log_opened = msg_open_file(log_path.c_str());
			if (!log_opened) {
				// 同じDLLを複数プロセスで開いたときも各個体の選択結果を残す。
				// 通常のファイル名は維持し、使用中の場合だけPID付きへ分ける。
				const auto separate_log = px4::util::path::GetFileBase() + L"." +
					std::to_wstring(GetCurrentProcessId()) + L".log";
				log_opened = msg_open_file(separate_log.c_str());
			}
		}
		if (log_opened)
			msg_set_mode(MSG_MODE_LOG_FILE);
		else
			msg_set_mode(MSG_MODE_NONE);
		msg_info("Init: directory configured\n");

		std::size_t num_packets = 1024;
		std::uintptr_t max_buffers = 64, min_buffers = 4;
		int data_ignore_count = 1;

		if (configs_.Exists(L"BonDriver")) {
			const px4::Config &bon_config = configs_.Get(L"BonDriver");
			const std::wstring &mode = bon_config.Get(L"System", L"ISDB-T");
			WCHAR path[MAX_PATH];

			if (!px4::util::ParseSystemStr(mode, systems_))
				return false;

			msg_info("Init: configured systems=0x%02x\n", static_cast<unsigned int>(systems_));

			driver_host_path_ = bon_config.Get(L"DriverHostPath", dir_path + L"DriverHost_PX4.exe");
			if (PathIsRelativeW(driver_host_path_.c_str()) && PathCanonicalizeW(path, (dir_path + driver_host_path_).c_str()))
				driver_host_path_ = path;

			name_ = bon_config.Get(L"Name", L"PX4");

			try {
				pipe_timeout_ = px4::util::wtoui32(bon_config.Get(L"PipeConnectTimeout"));
			} catch (const std::out_of_range &) {}

			try {
				tune_timeout_ = px4::util::wtoui32(bon_config.Get(L"TuneTimeout"));
			} catch (const std::out_of_range &) {}

			try {
				num_packets = px4::util::wtoui(bon_config.Get(L"NumberOfPacketsPerBuffer"));
				if (num_packets <= 0)
					return false;
			} catch (const std::out_of_range &) {}

			try {
				max_buffers = px4::util::wtoui(bon_config.Get(L"MaximumNumberOfBuffers"));
				if (max_buffers <= 0)
					return false;
			} catch (const std::out_of_range &) {}

			try {
				min_buffers = px4::util::wtoui(bon_config.Get(L"MinimumNumberOfBuffers"));
				if (min_buffers <= 0)
					return false;
			} catch (const std::out_of_range &) {}

			if (max_buffers < min_buffers)
				return false;

			try {
				data_ignore_count = px4::util::wtoi(bon_config.Get(L"NumberOfBuffersToIgnoreAfterPurge"));
				if (data_ignore_count < 0)
					return false;
			} catch (const std::out_of_range &) {}

			try {
				int display_error_message = px4::util::wtoi(bon_config.Get(L"DisplayErrorMessage"));
				if (display_error_message == 1) {
					display_error_message_ = true;
				}
			} catch (const std::out_of_range &) {}

			try {
				initial_channel_ = px4::util::wtoi(bon_config.Get(L"InitialChannel"));
			} catch (const std::out_of_range &) {}

			// GetSignalLevel() は値を 1 つしか返せないため、どの統計値を返すかを選択させる。
			{
				static const struct {
					const wchar_t *name;
					px4::command::StatType type;
				} signal_level_names[] = {
					{ L"CNR", px4::command::StatType::CNR },
					{ L"BER_A", px4::command::StatType::BER_A },
					{ L"BER_B", px4::command::StatType::BER_B },
					{ L"BER_C", px4::command::StatType::BER_C },
					{ L"PER_A", px4::command::StatType::PER_A },
					{ L"PER_B", px4::command::StatType::PER_B },
					{ L"PER_C", px4::command::StatType::PER_C },
					{ L"VBER", px4::command::StatType::VBER },
				};
				const std::wstring &signal_level = bon_config.Get(L"SignalLevel", L"CNR");
				bool found = false;

				for (const auto &n : signal_level_names) {
					if (!_wcsicmp(signal_level.c_str(), n.name)) {
						signal_level_stat_ = n.type;
						found = true;
						break;
					}
				}

				if (!found) {
					msg_err("Init: unknown SignalLevel\n");
					return false;
				}
			}
		} else {
			systems_ = px4::SystemType::ISDB_T;
			driver_host_path_ = dir_path + L"DriverHost_PX4.exe";
			name_ = L"PX4";
		}

		/* ISDB-C cable relays can be offset from the nominal 6 MHz channel
		 * centre.  Keep this a user-visible signed correction so it can be
		 * calibrated without editing every ChSet entry. */
		try {
			isdbc_frequency_offset_khz_ = px4::util::wtoi(
				configs_.Get(L"BonDriver.ISDB-C").Get(L"FrequencyOffsetKHz"));
			msg_info("Init: ISDB-C frequency offset=%d kHz\n", isdbc_frequency_offset_khz_);
		} catch (const std::out_of_range &) {}
		try {
			const auto modulation = px4::util::wtoui32(
				configs_.Get(L"BonDriver.ISDB-C").Get(L"Modulation"));
			if (modulation == 64 || modulation == 256) {
				isdbc_modulation_ = modulation;
				msg_info("Init: ISDB-C modulation forced to %uQAM\n", isdbc_modulation_);
			} else if (modulation != 0) {
				msg_warn("Init: unsupported ISDB-C modulation=%u; using automatic selection\n", modulation);
			}
		} catch (const std::out_of_range &) {}

		if ((systems_ & px4::SystemType::ISDB_T) == px4::SystemType::ISDB_T) {
			px4::ChannelSet chset_t;
			bool result;

			try {
				std::wstring chset_path = configs_.Get(L"BonDriver.ISDB-T").Get(L"ChSetPath");
				WCHAR path[MAX_PATH];

				if (PathIsRelativeW(chset_path.c_str()) && PathCanonicalizeW(path, (dir_path + chset_path).c_str()))
					chset_path = path;

				result = chset_t.Load(chset_path, px4::SystemType::ISDB_T);
			} catch (const std::out_of_range&) {
				result = false;
			}

			if (!result) {
				chset_t.Clear();
				result = chset_t.Load(dir_path + L"BonDriver_PX4-T.ChSet.txt", px4::SystemType::ISDB_T);
			}

			if (result)
				chset_.Merge(chset_t);
		}

		if ((systems_ & px4::SystemType::ISDB_S) == px4::SystemType::ISDB_S) {
			px4::ChannelSet chset_s;
			bool result;

			try {
				auto &config = configs_.Get(L"BonDriver.ISDB-S");

				try {
					lnb_power_ = !!px4::util::wtoi(config.Get(L"LNBPower"));
				} catch (const std::out_of_range &) {}

				std::wstring chset_path = config.Get(L"ChSetPath");
				WCHAR path[MAX_PATH];

				if (PathIsRelativeW(chset_path.c_str()) && PathCanonicalizeW(path, (dir_path + chset_path).c_str()))
					chset_path = path;

				result = chset_s.Load(chset_path, px4::SystemType::ISDB_S);
			} catch (const std::out_of_range&) {
				result = false;
			}

			if (!result) {
				chset_s.Clear();
				result = chset_s.Load(dir_path + L"BonDriver_PX4-S.ChSet.txt", px4::SystemType::ISDB_S);
			}

			if (result)
				chset_.Merge(chset_s);
		}

		if ((systems_ & px4::SystemType::ISDB_C) == px4::SystemType::ISDB_C) {
			px4::ChannelSet chset_c;
			bool result;

			try {
				std::wstring chset_path = configs_.Get(L"BonDriver.ISDB-C").Get(L"ChSetPath");
				WCHAR path[MAX_PATH];

				if (PathIsRelativeW(chset_path.c_str()) && PathCanonicalizeW(path, (dir_path + chset_path).c_str()))
					chset_path = path;

				result = chset_c.Load(chset_path, px4::SystemType::ISDB_C);
			} catch (const std::out_of_range&) {
				result = false;
			}

			if (!result) {
				chset_c.Clear();
				result = chset_c.Load(dir_path + L"BonDriver_PX4-C.ChSet.txt", px4::SystemType::ISDB_C);
			}

			if (result)
				chset_.Merge(chset_c);
		}

		receivers_.Load(configs_);

		quit_event_ = CreateEventW(nullptr, TRUE, FALSE, nullptr);
		if (!quit_event_)
			return false;

		ioq_.reset(new px4::IoQueue(px4::IoQueue::IoOperation::READ, iorp_, 188 * num_packets, max_buffers, min_buffers, data_ignore_count));
	} catch (const std::runtime_error &e) {
		if (display_error_message_) MessageBoxA(nullptr, e.what(), "BonDriver_PX4 (BonDriver::Init)", MB_OK);
		return false;
	} catch (...) {
		if (display_error_message_) MessageBoxA(nullptr, "Fatal error!", "BonDriver_PX4 (BonDriver::Init)", MB_OK);
		return false;
	}

	return true;
}

void BonDriver::Term() noexcept
{
	ioq_.reset();

	if (quit_event_) {
		CloseHandle(quit_event_);
		quit_event_ = nullptr;
	}
}

const BOOL BonDriver::OpenTuner()
{
	BOOL ret = TRUE;
	std::unique_lock<std::mutex> lock(mtx_);

	if (open_)
		return TRUE;

	try {
		// CloseTuner() が残した終了通知を消し、新しい読み出しワーカーだけを動かす
		if (!ResetEvent(quit_event_))
			throw BonDriverError("BonDriver::OpenTuner: ResetEvent() failed.");

		HANDLE startup_event;
		DWORD st;

		{
			SecurityAttributes sa(EVENT_ALL_ACCESS);
			startup_event = CreateEventW(sa.Get(), TRUE, FALSE, L"Global\\DriverHost_PX4_StartupEvent");
		}

		if (!startup_event) {
			throw BonDriverError("BonDriver::OpenTuner: CreateEventW(\"DriverHost_PX4_StartupEvent\") failed.");
		} else if (GetLastError() != ERROR_ALREADY_EXISTS) {
			STARTUPINFO si;
			PROCESS_INFORMATION pi;

			memset(&si, 0, sizeof(si));
			si.cb = sizeof(si);
			memset(&pi, 0, sizeof(pi));

			if (!CreateProcessW(driver_host_path_.c_str(), nullptr, nullptr, nullptr, FALSE, 0, nullptr, nullptr, &si, &pi)) {
				CloseHandle(startup_event);
				throw BonDriverError("BonDriver::OpenTuner: CreateProcessW() failed.");
			}

			CloseHandle(pi.hThread);
			CloseHandle(pi.hProcess);
		}

		st = WaitForSingleObject(startup_event, 10000);
		CloseHandle(startup_event);

		if (st != WAIT_OBJECT_0)
			throw BonDriverError("BonDriver::OpenTuner: WaitForSingleObject() failed.");

		std::unique_ptr<px4::PipeClient> ctrl_pipe(new px4::PipeClient());
		px4::PipeClient::PipeClientConfig ctrl_pipe_config;
		px4::command::ReceiverInfo ri_res;

		ctrl_pipe_config.stream_read = false;
		ctrl_pipe_config.timeout = pipe_timeout_;

		if (!ctrl_pipe->Connect(L"px4_ctrl_pipe", ctrl_pipe_config, nullptr))
			throw BonDriverError("BonDriver::OpenTuner: control pipe: cannot connect.");

		ctrl_client_.SetPipe(ctrl_pipe);

		try {
			for (std::size_t i = 0; ; i++) {
				const px4::command::ReceiverInfo &ri = receivers_.Get(i);

				if (ctrl_client_.Open(ri, systems_, &ri_res))
					break;
			}
		} catch (const std::out_of_range &) {
			throw BonDriverError("BonDriver::OpenTuner: no receivers available.");
		}

		px4::PipeClient::PipeClientConfig data_pipe_config;

		data_pipe_config.stream_read = true;
		data_pipe_config.timeout = pipe_timeout_;

		data_pipe_.reset(new px4::PipeClient());

		if (!data_pipe_->Connect(L"px4_data_pipe", data_pipe_config, nullptr))
			throw BonDriverError("BonDriver::OpenTuner: data pipe: cannot connect.");

		px4::command::DataCmd data_cmd;
		std::size_t ret_size;

		data_cmd.cmd = px4::command::DataCmdCode::SET_DATA_ID;
		data_cmd.data_id = ri_res.data_id;

		if (!data_pipe_->Write(&data_cmd, sizeof(data_cmd), ret_size))
			throw BonDriverError("BonDriver::OpenTuner: command failed.");

		if (!ctrl_client_.SetCapture(true))
			throw BonDriverError("BonDriver::OpenTuner: command failed.");

		ioq_->Start();

		open_ = TRUE;
		// ホスト側のログを有効にせず、実際に選ばれた個体をBonごとに確認できる。
		// 受信機名はホストが返す登録名。torneでは末尾に接続パス由来の個体IDを含む。
		msg_info("OpenTuner: selected DeviceName=\"%ls\" ReceiverName=\"%ls\" Index=%d PID=%lu\n",
			ri_res.device_name, ri_res.receiver_name, static_cast<int>(ri_res.index), GetCurrentProcessId());

		if (initial_channel_ >= 0 && systems_ == px4::SystemType::ISDB_C) {
			const DWORD initial_channel = static_cast<DWORD>(initial_channel_);

			lock.unlock();
			msg_info("OpenTuner: forcing initial ISDB-C channel=%lu\n", initial_channel);
			SetChannel(0, initial_channel);
			lock.lock();
		}
	} catch (const std::exception &e) {
		ret = FALSE;
		if (display_error_message_) MessageBoxA(nullptr, e.what(), "BonDriver_PX4 (BonDriver::OpenTuner)", MB_OK | MB_ICONERROR);
	} catch (...) {
		ret = FALSE;
		if (display_error_message_) MessageBoxA(nullptr, "Fatal error!", "BonDriver_PX4 (BonDriver::OpenTuner)", MB_OK | MB_ICONERROR);
	}

	if (!open_) {
		if (data_pipe_) {
			SetEvent(quit_event_);
			ioq_->Stop();
			data_pipe_.reset();
		}

		ctrl_client_.Close();
		ctrl_client_.ClearPipe();
	}

	return ret;
}

void BonDriver::CloseTuner()
{
	std::lock_guard<std::mutex> lock(mtx_);

	if (!open_)
		return;

	if (data_pipe_) {
		SetEvent(quit_event_);
		ioq_->Stop();
		data_pipe_.reset();
	}

	if (lnb_power_state_) {
		ctrl_client_.SetLnbVoltage(0);
		lnb_power_state_ = false;
	}

	ctrl_client_.Close();
	ctrl_client_.ClearPipe();

	space_ = 0;
	ch_ = 0;
	tuned_system_ = px4::SystemType::UNSPECIFIED;

	open_ = FALSE;

	return;
}

const BOOL BonDriver::SetChannel(const BYTE bCh)
{
	return SetChannel(0, bCh);
}

const float BonDriver::GetSignalLevel(void)
{
	std::lock_guard<std::mutex> lock(mtx_);

	if (!open_)
		return 0.0f;

	px4::command::StatSet stat_set;

	stat_set.num = 1;
	stat_set.data[0].type = signal_level_stat_;
	stat_set.data[0].value = 0;

	switch (signal_level_stat_) {
	case px4::command::StatType::BER_A:
	case px4::command::StatType::BER_B:
	case px4::command::StatType::BER_C:
	case px4::command::StatType::PER_A:
	case px4::command::StatType::PER_B:
	case px4::command::StatType::PER_C:
	case px4::command::StatType::VBER:
		// 誤り率では 0 が「誤りなし」を意味するため、取得失敗や測定未完了は負の値で区別する。
		if (!ctrl_client_.ReadStats(stat_set))
			return -1.0f;

		// 小数点以下 2 桁で表示するアプリケーションでも読めるよう、x 1e4 単位で返す。
		// RS 復号前 BER の 2.00 (2e-4) は ARIB の準誤りなし (QEF) の目安に相当する。
		if (signal_level_stat_ == px4::command::StatType::BER_A ||
		    signal_level_stat_ == px4::command::StatType::BER_B ||
		    signal_level_stat_ == px4::command::StatType::BER_C ||
		    signal_level_stat_ == px4::command::StatType::VBER)
			return static_cast<float>(stat_set.data[0].value) / 1000.0f;

		return static_cast<float>(stat_set.data[0].value) / 100.0f;

	default:
		break;
	}

	if (!ctrl_client_.ReadStats(stat_set))
		return 0.0f;

	return static_cast<float>(stat_set.data[0].value) / 1000.0f;
}

bool BonDriver::GetSignalStats(Px4SignalStats &stats)
{
	static const struct {
		px4::command::StatType type;
		std::uint32_t valid;
		bool is_ber;
		std::size_t index;
	} items[] = {
		{ px4::command::StatType::BER_A, PX4_SIGNAL_STATS_VALID_BER_A, true, 0 },
		{ px4::command::StatType::BER_B, PX4_SIGNAL_STATS_VALID_BER_B, true, 1 },
		{ px4::command::StatType::BER_C, PX4_SIGNAL_STATS_VALID_BER_C, true, 2 },
		{ px4::command::StatType::PER_A, PX4_SIGNAL_STATS_VALID_PER_A, false, 0 },
		{ px4::command::StatType::PER_B, PX4_SIGNAL_STATS_VALID_PER_B, false, 1 },
		{ px4::command::StatType::PER_C, PX4_SIGNAL_STATS_VALID_PER_C, false, 2 },
	};

	std::lock_guard<std::mutex> lock(mtx_);

	if (!open_)
		return false;

	stats.valid = 0;
	stats.cnr = 0;
	for (std::size_t i = 0; i < 3; i++) {
		stats.ber[i] = 0;
		stats.per[i] = 0;
	}
	stats.vber = 0;

	switch (tuned_system_) {
	case px4::SystemType::ISDB_T:
		stats.system = PX4_SIGNAL_SYSTEM_ISDB_T;
		break;

	case px4::SystemType::ISDB_S:
		stats.system = PX4_SIGNAL_SYSTEM_ISDB_S;
		break;

	case px4::SystemType::ISDB_C:
		stats.system = PX4_SIGNAL_SYSTEM_ISDB_C;
		break;

	default:
		// 選局前や選局失敗後の値は、どのチャンネルの品質か判断できないため返さない。
		stats.system = PX4_SIGNAL_SYSTEM_UNKNOWN;
		return true;
	}

	px4::command::StatSet stat_set;

	stat_set.num = 1;
	stat_set.data[0].type = px4::command::StatType::CNR;
	stat_set.data[0].value = 0;

	if (ctrl_client_.ReadStats(stat_set)) {
		stats.cnr = stat_set.data[0].value;
		stats.valid |= PX4_SIGNAL_STATS_VALID_CNR;
	}

	// DriverHost_PX4 側で同じ測定値を短時間再利用するため、項目ごとに要求しても
	// 復調器の読み出しは 1 回で済む。未対応の機種では各要求が失敗し、valid が立たない。
	for (const auto &item : items) {
		stat_set.num = 1;
		stat_set.data[0].type = item.type;
		stat_set.data[0].value = 0;

		if (ctrl_client_.ReadStats(stat_set)) {
			if (item.is_ber)
				stats.ber[item.index] = stat_set.data[0].value;
			else
				stats.per[item.index] = stat_set.data[0].value;
			stats.valid |= item.valid;
		}
	}

	stat_set.num = 1;
	stat_set.data[0].type = px4::command::StatType::VBER;
	stat_set.data[0].value = 0;

	if (ctrl_client_.ReadStats(stat_set)) {
		stats.vber = stat_set.data[0].value;
		stats.valid |= PX4_SIGNAL_STATS_VALID_VBER;
	}

	return true;
}

const DWORD BonDriver::WaitTsStream(const DWORD dwTimeOut)
{
	return (ioq_->WaitDataBuffer(std::chrono::milliseconds((dwTimeOut == INFINITE) ? 5000 : dwTimeOut))) ? WAIT_OBJECT_0 : WAIT_TIMEOUT;
}

const DWORD BonDriver::GetReadyCount(void)
{
	return static_cast<::DWORD>(ioq_->GetDataBufferCount() + (ioq_->HaveReadingBuffer() ? 1 : 0));
}

const BOOL BonDriver::GetTsStream(BYTE *pDst, DWORD *pdwSize, DWORD *pdwRemain)
{
	if (!pDst || !pdwSize)
		return FALSE;

	std::size_t size, remain;

	if (!ioq_->Read(pDst, size, remain, false))
		return FALSE;

	*pdwSize = static_cast<::DWORD>(size);
	if (pdwRemain)
		*pdwRemain = static_cast<::DWORD>(remain);

	return TRUE;
}

const BOOL BonDriver::GetTsStream(BYTE **ppDst, DWORD *pdwSize, DWORD *pdwRemain)
{
	if (!ppDst || !pdwSize)
		return FALSE;

	std::size_t size, remain;

	if (!ioq_->ReadBuffer(reinterpret_cast<void **>(ppDst), size, remain, false))
		return FALSE;

	*pdwSize = static_cast<::DWORD>(size);
	if (pdwRemain)
		*pdwRemain = static_cast<::DWORD>(remain);

	return TRUE;
}

void BonDriver::PurgeTsStream(void)
{
	{
		px4::command::DataCmd data_cmd;
		std::size_t ret_size;
		std::lock_guard<std::mutex> lock(mtx_);

		data_cmd.cmd = px4::command::DataCmdCode::PURGE;
		data_pipe_->Write(&data_cmd, sizeof(data_cmd), ret_size);
	}

	ioq_->PurgeDataBuffer();
	return;
}

void BonDriver::Release(void)
{
	delete this;
}

LPCTSTR BonDriver::GetTunerName(void)
{
	return name_.c_str();
}

const BOOL BonDriver::IsTunerOpening(void)
{
	return open_;
}

LPCTSTR BonDriver::EnumTuningSpace(const DWORD dwSpace)
{
	msg_info("EnumTuningSpace: space=%lu\n", dwSpace);

	try {
		return chset_.GetSpaceName(dwSpace).c_str();
	} catch (const std::out_of_range&) {
		return nullptr;
	}
}

LPCTSTR BonDriver::EnumChannelName(const DWORD dwSpace, const DWORD dwChannel)
{
	msg_info("EnumChannelName: space=%lu channel=%lu\n", dwSpace, dwChannel);

	try {
		return chset_.GetChannel(dwSpace, dwChannel).name.c_str();
	} catch (const std::out_of_range&) {
		return nullptr;
	}
}

const BOOL BonDriver::SetChannel(const DWORD dwSpace, const DWORD dwChannel)
{
	msg_info("SetChannel: space=%lu channel=%lu open=%d\n", dwSpace, dwChannel, open_);

	if (!open_) {
		msg_warn("SetChannel: tuner is not open\n");
		return FALSE;
	}

	if (!chset_.ExistsChannel(dwSpace, dwChannel)) {
		msg_warn("SetChannel: channel does not exist in the loaded ChannelSet\n");
		return FALSE;
	}

	const px4::ChannelSet::ChannelInfo &channel = chset_.GetChannel(dwSpace, dwChannel);
	px4::SystemType system = chset_.GetSpaceSystem(dwSpace);
	std::uint32_t real_freq, num_param = 0;

	msg_info("SetChannel: resolved system=0x%02x, ptx_ch=%u, tsid=%u, freq=%u kHz\n",
		static_cast<unsigned int>(system), channel.ptx_ch, channel.tsid, channel.freq_khz);

	switch (system) {
	case px4::SystemType::ISDB_T:
		if ((channel.ptx_ch >= 3 && channel.ptx_ch <= 12) || (channel.ptx_ch >= 22 && channel.ptx_ch <= 62)) {
			// CATV C13-22ch, C23-63ch
			real_freq = 93143 + (channel.ptx_ch * 6000);

			if (channel.ptx_ch == 12)
				real_freq += 2000;
		} else if (channel.ptx_ch >= 63 && channel.ptx_ch <= 112) {
			// UHF 13-62ch
			real_freq = 95143 + (channel.ptx_ch * 6000);
		} else {
			// unknown channel
			return FALSE;
		}

		break;

	case px4::SystemType::ISDB_S:
		if (channel.ptx_ch <= 11) {
			// BS
			real_freq = 1049480 + (channel.ptx_ch * 38360);
		} else if (channel.ptx_ch <= 23) {
			// CS 110
			real_freq = 1613000 + ((channel.ptx_ch - 12) * 40000);
		} else {
			// unknown channel
			return FALSE;
		}

		num_param = 1;

		break;

	case px4::SystemType::ISDB_C:
		if (channel.freq_khz) {
			/* UHF and non-standard CATV relay frequencies are specified directly. */
			real_freq = channel.freq_khz;
		} else if ((channel.ptx_ch >= 3 && channel.ptx_ch <= 12) || (channel.ptx_ch >= 22 && channel.ptx_ch <= 62)) {
			// J.83C transmodulation: the carrier is centred on the 6 MHz cable channel.
			real_freq = 93000 + (channel.ptx_ch * 6000);

			if (channel.ptx_ch == 12)
				real_freq += 2000;
		} else {
			return FALSE;
		}

		{
			const std::int32_t frequency_offset = channel.has_isdbc_freq_offset ?
				channel.isdbc_freq_offset_khz : isdbc_frequency_offset_khz_;
			const std::int64_t adjusted_freq = static_cast<std::int64_t>(real_freq) +
				frequency_offset;

			if (adjusted_freq <= 0 || adjusted_freq > (std::numeric_limits<std::uint32_t>::max)()) {
				msg_warn("SetChannel: invalid ISDB-C frequency correction\n");
				return FALSE;
			}
			real_freq = static_cast<std::uint32_t>(adjusted_freq);
			msg_info("SetChannel: ISDB-C frequency offset=%d kHz%s\n", frequency_offset,
				channel.has_isdbc_freq_offset ? " (ChSet override)" : "");
		}

		num_param = channel.is_tsmf ? (channel.tsmf_output_tlv ? 7 : 6) : 3;
		break;

	default:
		// unknown system
		msg_warn("SetChannel: unsupported system\n");
		return FALSE;
	}

	/*
	 * CtrlCmdClient::SetParams() は固定長の ParameterSet を値でコピーするため、
	 * params を使わない地上波でも構造体1個分を確保しないと末尾を範囲外参照する
	 * 使わない領域もそのまま送るので、確保した時点で0で埋めておく
	 */
	px4::command::ParameterSet *param_set = reinterpret_cast<px4::command::ParameterSet*>(new std::uint8_t[std::max<std::size_t>(sizeof(*param_set), sizeof(*param_set) - sizeof(param_set->params) + (sizeof(param_set->params[0]) * num_param))]());

	param_set->system = system;
	param_set->freq = real_freq;
	param_set->num = num_param;

	if (system == px4::SystemType::ISDB_S && num_param) {
		param_set->params[0].type = px4::command::ParameterType::STREAM_ID;
		param_set->params[0].value = channel.tsid;
	}

	if (system == px4::SystemType::ISDB_C && num_param) {
		param_set->params[0].type = px4::command::ParameterType::BANDWIDTH;
		param_set->params[0].value = 6;
		param_set->params[1].type = px4::command::ParameterType::SYMBOL_RATE;
		param_set->params[1].value = 5274;
		param_set->params[2].type = px4::command::ParameterType::MODULATION;
		/*
		 * 0 means automatic ISDB-C constellation selection in DriverHost.
		 * It tries the 64QAM profile first, then retries with 256QAM when
		 * there is no TS lock.  This keeps ChSet independent of a CATV
		 * operator's per-channel QAM choice, like BonDriver_BDA's
		 * TransModulation channel generation.
		 */
		param_set->params[2].value = channel.isdbc_modulation ?
			channel.isdbc_modulation : isdbc_modulation_;
		msg_info("SetChannel: ISDB-C modulation=%uQAM%s\n",
			param_set->params[2].value,
			channel.isdbc_modulation ? " (ChSet override)" :
			(isdbc_modulation_ ? " (INI override)" : " (automatic)"));
		if (channel.is_tsmf) {
			param_set->params[3].type = px4::command::ParameterType::TSMF_MODE;
			param_set->params[3].value = 1;
			param_set->params[4].type = px4::command::ParameterType::TSMF_RELATIVE_STREAM;
			param_set->params[4].value = channel.tsmf_relative_stream;
			param_set->params[5].type = px4::command::ParameterType::TSMF_SLOT_OFFSET;
			param_set->params[5].value = static_cast<std::uint32_t>(channel.tsmf_slot_offset);
			if (channel.tsmf_output_tlv) {
				param_set->params[6].type = px4::command::ParameterType::TSMF_OUTPUT_TLV;
				param_set->params[6].value = 1;
			}
			msg_info("SetChannel: TSMF relative stream=%u, slot offset=%d\n",
				static_cast<unsigned int>(channel.tsmf_relative_stream),
				channel.tsmf_slot_offset);
			if (channel.tsmf_output_tlv)
				msg_info("SetChannel: TSMF output=raw TLV (dantto4k input)\n");
		}
	}

	bool ret = true;

	try {
		std::lock_guard<std::mutex> lock(mtx_);

		if (lnb_power_) {
			if (system == px4::SystemType::ISDB_S) {
				if (!lnb_power_state_) {
					ret = ctrl_client_.SetLnbVoltage(15);
					lnb_power_state_ = true;
				}
			} else if (lnb_power_state_) {
				ret = ctrl_client_.SetLnbVoltage(0);
				lnb_power_state_ = false;
			}
		}

		if (ret) {
			ret = ctrl_client_.SetParams(*param_set);
			if (ret)
				ret = ctrl_client_.Tune(tune_timeout_);
		}
	} catch (const std::exception &e) {
		if (display_error_message_) MessageBoxA(nullptr, e.what(), "BonDriver_PX4 (BonDriver::SetChannel)", MB_OK | MB_ICONERROR);
	} catch (...) {
		if (display_error_message_) MessageBoxA(nullptr, "Fatal error!", "BonDriver_PX4 (BonDriver::SetChannel)", MB_OK | MB_ICONERROR);
	}

	delete[] reinterpret_cast<std::uint8_t*>(param_set);

	PurgeTsStream();

	if (ret) {
		// succeeded
		space_ = dwSpace;
		ch_ = dwChannel;
		tuned_system_ = system;
		msg_info("SetChannel: succeeded\n");
	} else {
		tuned_system_ = px4::SystemType::UNSPECIFIED;
		msg_warn("SetChannel: failed (DriverHost rejected the tune or lock timed out)\n");
	}

	return !!ret;
}

const DWORD BonDriver::GetCurSpace(void)
{
	return space_;
}

const DWORD BonDriver::GetCurChannel(void)
{
	return ch_;
}

bool BonDriver::ReadProvider::Start()
{
	SetThreadPriority(GetCurrentThread(), THREAD_PRIORITY_HIGHEST);
	return true;
}

void BonDriver::ReadProvider::Stop()
{
	return;
}

bool BonDriver::ReadProvider::Do(void *buf, std::size_t &size)
{
	return parent_.data_pipe_->Read(buf, size, size, parent_.quit_event_);
}

} // namespace px4

#pragma warning(disable: 4273)
extern "C" IBonDriver* CreateBonDriver()
{
	try {
		auto bon = new px4::BonDriver();

		if (!bon)
			return nullptr;

		if (!bon->Init()) {
			msg_err("CreateBonDriver: Init failed\n");
			delete bon;
			return nullptr;
		}

		{
			std::lock_guard<std::mutex> lock(g_signal_stats_mtx);
			g_signal_stats_instance = bon;
		}

		return bon;
	} catch (const std::exception &e) {
		MessageBoxA(nullptr, e.what(), "BonDriver_PX4 (CreateBonDriver)", MB_ICONERROR | MB_OK);
		return nullptr;
	} catch (...) {
		MessageBoxA(nullptr, "Fatal error!", "BonDriver_PX4 (CreateBonDriver)", MB_ICONERROR | MB_OK);
		return nullptr;
	}
}
#pragma warning(default: 4273)

// TVTest プラグインなどが C/N を GetSignalLevel() のまま表示しつつ、BER と PER を
// 読み出すための入口。定義は px4_signal_stats.h を参照。
static_assert(PX4_SIGNAL_STATS_MIN_SIZE == offsetof(Px4SignalStats, vber),
	"PX4_SIGNAL_STATS_MIN_SIZE must match the layout before vber was added");

extern "C" BOOL WINAPI PX4GetSignalStats(Px4SignalStats *stats)
{
	if (!stats || stats->size < PX4_SIGNAL_STATS_MIN_SIZE)
		return FALSE;

	try {
		std::lock_guard<std::mutex> lock(g_signal_stats_mtx);

		if (!g_signal_stats_instance)
			return FALSE;

		// 古い呼び出し側の構造体を越えて書き込まないよう、呼び出し側の大きさまでだけ写す。
		Px4SignalStats full = {};
		const uint32_t size = stats->size;

		if (!g_signal_stats_instance->GetSignalStats(full))
			return FALSE;

		full.size = size;
		std::memcpy(stats, &full, (std::min)(static_cast<std::size_t>(size), sizeof(full)));
		return TRUE;
	} catch (...) {
		return FALSE;
	}
}

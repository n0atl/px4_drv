// isdbc_freq_sweep.cpp
//
// ISDB-C (トラモジ) の選局周波数補正と変調方式を掃引し、各点の同期可否、
// 選局所要時間、CNR (GetSignalLevel)、TS 受信量、同期バイト不一致、
// transport error indicator を CSV で出力する実機診断ツールです。
//
// 掃引点は専用の BonDriver (DLL のコピー) と専用 ChSet に1点1チャンネルで
// 定義し、全空間・全チャンネルを順に選局します。通常の ChSet と INI は
// 変更しません。
//
// 使い方: isdbc_freq_sweep.exe <BonDriver.dll> <出力CSV> [TS観測ms]
//
// 準備:
//   1. BonDriver_PX-MLT.dll を BonDriver_PX-MLT_sweep.dll として複製し、
//      BonDriver_PX-MLT.ini も BonDriver_PX-MLT_sweep.ini として複製します。
//      複製した INI は System="ISDB-C"、[BonDriver.ISDB-C] の ChSetPath を
//      BonDriver_PX-MLT_sweep.ChSet.txt にします。
//   2. isdbc_freq_sweep_chset.py で掃引用 ChSet を生成します。
//   3. 試験中はチューナーを他のアプリケーションで使用しないでください。
//      掃引は選局を繰り返すため、録画や視聴と競合します。
//
// ビルド (x64 Native Tools コマンドプロンプト):
//   cl /utf-8 /std:c++17 /EHsc /O2 /MT /DUNICODE /D_UNICODE
//      /D_CRT_SECURE_NO_WARNINGS /I..\include isdbc_freq_sweep.cpp

#include <chrono>
#include <cstdio>
#include <cstdint>
#include <string>
#include <vector>

#include <windows.h>

#include "IBonDriver2.h"

namespace {

struct Sample {
	DWORD packets = 0;
	DWORD sync_errors = 0;
	DWORD tei = 0;
	float cnr_min = 1e9f, cnr_max = -1e9f, cnr_sum = 0.0f;
	int cnr_count = 0;
};

/* TS を一定時間読み、188 バイト単位で同期と TEI を数える */
void Observe(IBonDriver2 *bon, DWORD ms, Sample &s)
{
	const auto deadline = std::chrono::steady_clock::now() + std::chrono::milliseconds(ms);
	auto next_cnr = std::chrono::steady_clock::now();
	std::vector<BYTE> carry;

	while (std::chrono::steady_clock::now() < deadline) {
		if (std::chrono::steady_clock::now() >= next_cnr) {
			const float v = bon->GetSignalLevel();
			s.cnr_min = min(s.cnr_min, v);
			s.cnr_max = max(s.cnr_max, v);
			s.cnr_sum += v;
			s.cnr_count++;
			next_cnr += std::chrono::milliseconds(250);
		}
		bon->WaitTsStream(100);
		BYTE *buf = nullptr;
		DWORD size = 0, remain = 0;
		while (bon->GetTsStream(&buf, &size, &remain) && buf && size) {
			carry.insert(carry.end(), buf, buf + size);
			std::size_t off = 0;
			while (carry.size() - off >= 188) {
				if (carry[off] != 0x47) {
					s.sync_errors++;
					/* 次の同期バイトまで進めて境界を回復する */
					off++;
					while (off < carry.size() && carry[off] != 0x47)
						off++;
					continue;
				}
				s.packets++;
				if (carry[off + 1] & 0x80)
					s.tei++;
				off += 188;
			}
			carry.erase(carry.begin(), carry.begin() + off);
			if (!remain)
				break;
		}
	}
}

std::string Narrow(LPCTSTR w)
{
	if (!w)
		return std::string();
	char buf[256];
	WideCharToMultiByte(CP_UTF8, 0, w, -1, buf, sizeof(buf), nullptr, nullptr);
	return buf;
}

} // namespace

int wmain(int argc, wchar_t **argv)
{
	if (argc < 3) {
		std::fprintf(stderr, "usage: isdbc_freq_sweep <BonDriver.dll> <out.csv> [observe_ms]\n");
		return 2;
	}
	const DWORD observe_ms = (argc >= 4) ? static_cast<DWORD>(_wtoi(argv[3])) : 1500;

	HMODULE mod = LoadLibraryW(argv[1]);
	if (!mod) {
		std::fprintf(stderr, "LoadLibrary failed: %lu\n", GetLastError());
		return 1;
	}
	auto create = reinterpret_cast<IBonDriver *(*)()>(GetProcAddress(mod, "CreateBonDriver"));
	if (!create) {
		std::fprintf(stderr, "CreateBonDriver not found\n");
		return 1;
	}
	/* DLL 境界を越える RTTI に依存しないよう、BonDriver の単一継承を前提に変換する */
	IBonDriver2 *bon = static_cast<IBonDriver2 *>(create());
	if (!bon) {
		std::fprintf(stderr, "CreateBonDriver failed\n");
		return 1;
	}
	if (!bon->OpenTuner()) {
		std::fprintf(stderr, "OpenTuner failed\n");
		bon->Release();
		return 1;
	}

	FILE *out = _wfopen(argv[2], L"w");
	if (!out) {
		std::fprintf(stderr, "cannot open output\n");
		bon->CloseTuner();
		bon->Release();
		return 1;
	}
	std::fprintf(out, "time,space,channel,name,tune_ok,tune_ms,packets,sync_errors,tei,cnr_avg,cnr_min,cnr_max\n");

	for (DWORD space = 0; bon->EnumTuningSpace(space); space++) {
		for (DWORD ch = 0; bon->EnumChannelName(space, ch); ch++) {
			const std::string name = Narrow(bon->EnumChannelName(space, ch));
			const auto t0 = std::chrono::steady_clock::now();
			const BOOL ok = bon->SetChannel(space, ch);
			const auto tune_ms = std::chrono::duration_cast<std::chrono::milliseconds>(
				std::chrono::steady_clock::now() - t0).count();

			Sample s;
			/* 同期できなかった点でも CNR を読むため、短時間だけ観測する */
			Observe(bon, ok ? observe_ms : 500, s);

			SYSTEMTIME st;
			GetLocalTime(&st);
			const float avg = s.cnr_count ? s.cnr_sum / s.cnr_count : 0.0f;
			std::fprintf(out, "%02u:%02u:%02u.%03u,%lu,%lu,%s,%d,%lld,%lu,%lu,%lu,%.2f,%.2f,%.2f\n",
				st.wHour, st.wMinute, st.wSecond, st.wMilliseconds, space, ch, name.c_str(),
				ok ? 1 : 0, static_cast<long long>(tune_ms), s.packets, s.sync_errors, s.tei,
				avg, s.cnr_count ? s.cnr_min : 0.0f, s.cnr_count ? s.cnr_max : 0.0f);
			std::fflush(out);
			std::printf("%-28s ok=%d tune=%5lldms pkts=%7lu tei=%5lu cnr=%.2f\n", name.c_str(),
				ok ? 1 : 0, static_cast<long long>(tune_ms), s.packets, s.tei, avg);
		}
	}

	std::fclose(out);
	bon->CloseTuner();
	bon->Release();
	return 0;
}

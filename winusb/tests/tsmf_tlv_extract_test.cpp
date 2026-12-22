// tsmf_tlv_extract_test.cpp
//
// TSMF の分割 TLV (PID 0x002d) から TLV バイト列を再構成する処理を、実機なしで
// 検証します。送信側モデルで TLV 列を 188 バイトのスロットへ分割し、
// StreamBuffer::Write へ順に渡して、出力が元の TLV 列と一致するかを確かめます。
//
// 分割 TLV の形式:
//   開始パケット (TLV 開始指示 = 1): 4 バイト目がポインタ、ペイロード 184 バイト。
//     ポインタは次の TLV の開始位置で、184 は「このパケット内に開始がなく、
//     次のパケットの先頭から始まる」ことを示します。
//   継続パケット: 3 バイトのヘッダに続くペイロード 185 バイト。
//
// ポインタ 184 は前の TLV の総長が 185 の倍数 + 183 のときに実放送で発生し、
// 以前の実装はこのパケットを破棄して 2 つの TLV を壊していました。

#include <cstdarg>
#include <cstdint>
#include <cstdio>
#include <cstring>
#include <random>
#include <thread>
#include <vector>

#include "receiver_base.hpp"
#include "msg.h"

/* 試験ではログ出力を捨てます */
extern "C" int msg_printf(const char *format, ...)
{
	(void)format;
	return 0;
}

namespace {

std::uint32_t Crc32(const std::uint8_t *data, std::size_t size)
{
	std::uint32_t crc = 0xffffffff;
	for (std::size_t i = 0; i < size; i++) {
		crc ^= static_cast<std::uint32_t>(data[i]) << 24;
		for (int bit = 0; bit < 8; bit++)
			crc = (crc & 0x80000000) ? ((crc << 1) ^ 0x04c11db7) : (crc << 1);
	}
	return crc;
}

/* 相対ストリーム 1 だけが有効で、52 スロットすべてを割り当てたフレームヘッダ */
std::vector<std::uint8_t> MakeHeader()
{
	std::vector<std::uint8_t> p(188, 0xff);
	p[0] = 0x47; p[1] = 0x00; p[2] = 0x2f; p[3] = 0x10;
	p[4] = 0x1a; p[5] = 0x86;
	p[6] = 0x01;
	std::memset(&p[7], 0, 66);
	p[7] = 0x80;
	for (int i = 73; i < 99; i++)
		p[i] = 0x11;
	std::memset(&p[99], 0, 85);
	/* stream_type ビット 0 は TLV を示します */
	p[125] = 0x00;
	const std::uint32_t crc = Crc32(&p[4], 180);
	for (int i = 0; i < 4; i++)
		p[184 + i] = static_cast<std::uint8_t>(crc >> (24 - 8 * i));
	return p;
}

struct Packetizer {
	/* true にすると、ポインタ 184 の直後のパケットを継続パケットで送ります */
	bool continuation_after_184;
	std::vector<std::vector<std::uint8_t>> packets;
	int pointer184 = 0;

	void Run(const std::vector<std::uint8_t> &stream, const std::vector<std::size_t> &starts)
	{
		std::size_t pos = 0, si = 0;
		bool force_cont = false;
		while (pos < stream.size()) {
			while (si < starts.size() && starts[si] < pos)
				si++;
			const bool has_start = si < starts.size() && starts[si] < pos + 185;
			std::vector<std::uint8_t> p(188, 0xff);
			p[0] = 0x47; p[2] = 0x2d;
			if (has_start && !(force_cont && starts[si] == pos)) {
				const std::size_t ptr = starts[si] - pos;
				p[1] = 0x40;
				p[3] = static_cast<std::uint8_t>(ptr);
				if (ptr == 184)
					pointer184++;
				const std::size_t n = std::min<std::size_t>(184, stream.size() - pos);
				std::memcpy(&p[4], &stream[pos], n);
				pos += 184;
				force_cont = (ptr == 184) && continuation_after_184;
			} else {
				p[1] = 0x00;
				const std::size_t n = std::min<std::size_t>(185, stream.size() - pos);
				std::memcpy(&p[3], &stream[pos], n);
				pos += 185;
				force_cont = false;
			}
			packets.push_back(std::move(p));
		}
	}
};

bool RunCase(bool continuation_after_184, unsigned int seed)
{
	std::mt19937 rng(seed);
	std::vector<std::uint8_t> stream;
	std::vector<std::size_t> starts;
	for (int i = 0; i < 20000; i++) {
		std::size_t total;
		const int r = rng() % 4;
		if (r == 0)
			total = 183 + 185 * (1 + rng() % 8);	/* ポインタ 184 を誘発する長さ */
		else if (r == 1)
			total = 184;
		else
			total = 5 + rng() % 1600;
		starts.push_back(stream.size());
		stream.push_back(0x7f);
		stream.push_back(0x03);
		stream.push_back(static_cast<std::uint8_t>((total - 4) >> 8));
		stream.push_back(static_cast<std::uint8_t>(total - 4));
		for (std::size_t k = 4; k < total; k++)
			stream.push_back(static_cast<std::uint8_t>(rng()));
	}
	/* 最後の TLV を確定させるための終端 TLV */
	const std::size_t expected_size = stream.size();
	starts.push_back(stream.size());
	static const std::uint8_t null_tlv_header[4] = { 0x7f, 0xff, 0x01, 0x8c };
	for (int k = 0; k < 400; k++)
		stream.push_back(k < 4 ? null_tlv_header[k] : 0xff);

	Packetizer pk{ continuation_after_184 };
	pk.Run(stream, starts);

	px4::ReceiverBase::StreamBuffer sb;
	sb.Alloc(64 * 1024 * 1024);
	sb.SetThresholdSize(1);
	sb.SetTsmfRelativeStream(true, 0, 0, true);
	sb.Start();

	std::vector<std::uint8_t> out;
	std::thread reader([&] {
		sb.HandleRead(1 << 20, [&](const void *buf, std::size_t size) {
			const auto *b = static_cast<const std::uint8_t *>(buf);
			out.insert(out.end(), b, b + size);
			return out.size() < expected_size;
		});
	});

	const auto header = MakeHeader();
	std::size_t slot = 52;
	for (const auto &p : pk.packets) {
		if (slot == 52) {
			std::size_t sz = 188;
			sb.Write(header.data(), sz);
			slot = 0;
		}
		std::size_t sz = 188;
		sb.Write(p.data(), sz);
		sb.NotifyWrite();
		slot++;
	}
	/* 読み出し側が期待量に達しない場合でも終了させます */
	for (int i = 0; i < 200 && out.size() < expected_size; i++)
		std::this_thread::sleep_for(std::chrono::milliseconds(10));
	sb.StopRequest();
	reader.join();
	sb.Stop();

	const bool ok = out.size() >= expected_size &&
		std::memcmp(out.data(), stream.data(), expected_size) == 0;
	std::printf("%s: continuation_after_184=%d pointer184=%d expected=%zu got=%zu\n",
		ok ? "PASS" : "FAIL", continuation_after_184 ? 1 : 0, pk.pointer184,
		expected_size, out.size());
	if (!ok) {
		for (std::size_t i = 0; i < expected_size && i < out.size(); i++) {
			if (out[i] != stream[i]) {
				std::printf("  first mismatch at %zu\n", i);
				break;
			}
		}
	}
	return ok && pk.pointer184 > 0;
}

/* 普通の TS パケット (PID は pid、連続カウンタは k) */
std::vector<std::uint8_t> MakeTs(std::uint16_t pid, std::size_t k)
{
	std::vector<std::uint8_t> p(188, 0x00);
	p[0] = 0x47; p[1] = static_cast<std::uint8_t>(pid >> 8); p[2] = static_cast<std::uint8_t>(pid);
	p[3] = static_cast<std::uint8_t>(0x10 | (k & 0x0f));
	p[4] = static_cast<std::uint8_t>(k);
	return p;
}

/* TS 番号 stream で選び出しを有効にした StreamBuffer へ packets を順に書き、出力されたパケットを返す */
std::vector<std::vector<std::uint8_t>> Collect(std::uint8_t stream, const std::vector<std::vector<std::uint8_t>> &packets)
{
	px4::ReceiverBase::StreamBuffer sb;
	sb.Alloc(16 * 1024 * 1024);
	sb.SetThresholdSize(1);
	sb.Start();
	sb.SetTsmfRelativeStream(true, stream, 0, false);
	for (const auto &p : packets) {
		std::size_t sz = 188;
		sb.Write(p.data(), sz);
	}
	sb.NotifyWrite();
	std::vector<std::uint8_t> out;
	std::thread reader([&] {
		sb.HandleRead(1 << 20, [&](const void *buf, std::size_t size) {
			const auto *b = static_cast<const std::uint8_t *>(buf);
			out.insert(out.end(), b, b + size);
			return true;
		});
	});
	std::this_thread::sleep_for(std::chrono::milliseconds(200));
	sb.StopRequest();
	reader.join();
	sb.Stop();
	std::vector<std::vector<std::uint8_t>> result;
	for (std::size_t i = 0; i + 188 <= out.size(); i += 188)
		result.emplace_back(out.begin() + i, out.begin() + i + 188);
	return result;
}

/* TSMF でない搬送波を TS 番号 0 で選局すると、ヘッダを待つ区間の後はそのまま出力する。
 * TS 番号 1 では従来どおり何も出力しない。TSMF の搬送波では素通しにならず、空きスロットの null を出さない */
bool RunPassThroughCases()
{
	bool ok = true;
	const std::size_t wait = 53 * 8;
	std::vector<std::vector<std::uint8_t>> plain;
	for (std::size_t k = 0; k < 2000; k++)
		plain.push_back(MakeTs(0x100, k));
	auto out = Collect(0, plain);
	bool pass = out.size() == plain.size() - wait && !out.empty() && out.front() == plain[wait] && out.back() == plain.back();
	std::printf("%s: plain carrier, TS 0 passes through after %zu packets (got %zu)\n", pass ? "PASS" : "FAIL", wait, out.size());
	ok &= pass;
	out = Collect(1, plain);
	pass = out.empty();
	std::printf("%s: plain carrier, TS 1 outputs nothing (got %zu)\n", pass ? "PASS" : "FAIL", out.size());
	ok &= pass;

	/* 相対ストリーム 1 にスロット 0〜25、残りを空き (null) にした TSMF */
	auto header = MakeHeader();
	for (int i = 73; i < 99; i++)
		header[i] = i < 86 ? 0x11 : 0x00;
	const std::uint32_t crc = Crc32(&header[4], 180);
	for (int i = 0; i < 4; i++)
		header[184 + i] = static_cast<std::uint8_t>(crc >> (24 - 8 * i));
	std::vector<std::vector<std::uint8_t>> tsmf;
	std::size_t selected = 0;
	for (int frame = 0; frame < 40; frame++) {
		tsmf.push_back(header);
		for (int slot = 0; slot < 52; slot++) {
			if (slot < 26) {
				tsmf.push_back(MakeTs(0x200, selected++));
			} else {
				tsmf.push_back(MakeTs(0x1fff, 0));
			}
		}
	}
	out = Collect(0, tsmf);
	bool no_null = true;
	for (const auto &p : out)
		no_null &= ((p[1] & 0x1f) << 8 | p[2]) == 0x200;
	pass = out.size() == selected && no_null;
	std::printf("%s: TSMF carrier, TS 0 is selected without pass-through (got %zu of %zu, no null=%d)\n",
		pass ? "PASS" : "FAIL", out.size(), selected, no_null ? 1 : 0);
	ok &= pass;
	return ok;
}

} // namespace

int main()
{
	bool ok = true;
	ok &= RunCase(false, 1);
	ok &= RunCase(true, 2);
	ok &= RunPassThroughCases();
	return ok ? 0 : 1;
}

#include "bit_reader.h"
#include "utility.h"



void InitBitReaderCxt(BitReaderCxt* br, const void * buffer)
{
	br->Buffer = buffer;
	br->Position = 0;
}

uint32_t ReadInt(BitReaderCxt* br, const int bits)
{
    const uint32_t value = PeekInt(br, bits);
	br->Position += bits;
	return value;
}

int32_t ReadSignedInt(BitReaderCxt* br, const int bits)
{
	const int value = PeekInt(br, bits);
	br->Position += bits;
	return SignExtend32(value, bits);
}

int ReadOffsetBinary(BitReaderCxt* br, const int bits)
{
	const int offset = 1 << (bits - 1);
	const int value = PeekInt(br, bits) - offset;
	br->Position += bits;
	return value;
}

uint32_t PeekInt(BitReaderCxt* br, const int bits)
{
    // The 48 kHz HQ profile has exactly 330 bytes. Huffman lookahead
    // may extend past the last code; only consumed bits count.
    if (bits <= 0 || bits > 16 || (unsigned)br->Position >= 330*8) return 0;
    unsigned index = br->Position / 8;
    uint32_t value = (uint32_t)br->Buffer[index] << 16;
    if (index + 1 < 330) value |= (uint32_t)br->Buffer[index + 1] << 8;
    if (index + 2 < 330) value |= br->Buffer[index + 2];
    return (value >> (24 - bits - br->Position % 8)) & ((1u << bits) - 1);
}

void AlignPosition(BitReaderCxt* br, const unsigned int multiple)
{
	const int position = br->Position;
	if (position % multiple == 0)
	{
		return;
	}

	br->Position = position + multiple - position % multiple;
}

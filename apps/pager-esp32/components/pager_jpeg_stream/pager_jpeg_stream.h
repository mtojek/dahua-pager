#pragma once

#include <stdbool.h>
#include <stddef.h>
#include <stdint.h>

typedef bool (*pager_jpeg_block_callback_t)(const uint8_t *pixels, size_t length,
                                            uint16_t width, uint16_t height, uint16_t y,
                                            void *context);

int pager_jpeg_decode_blocks(const uint8_t *jpeg, size_t jpeg_length,
                             pager_jpeg_block_callback_t callback, void *context,
                             uint16_t *image_width, uint16_t *image_height);

int pager_jpeg_decode_scaled(const uint8_t *jpeg, size_t jpeg_length,
                             pager_jpeg_block_callback_t callback, void *context,
                             uint16_t *image_width, uint16_t *image_height);

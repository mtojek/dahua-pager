#include "pager_jpeg_stream.h"

#include <limits.h>
#include <stdlib.h>

#include "esp_jpeg_dec.h"

int pager_jpeg_decode_blocks(const uint8_t *jpeg, size_t jpeg_length,
                             pager_jpeg_block_callback_t callback, void *context,
                             uint16_t *image_width, uint16_t *image_height)
{
    if (jpeg == NULL || jpeg_length == 0 || jpeg_length > INT_MAX ||
        callback == NULL || image_width == NULL || image_height == NULL) {
        return -1;
    }

    jpeg_error_t result = JPEG_ERR_OK;
    jpeg_dec_handle_t decoder = NULL;
    jpeg_dec_io_t io = {0};
    jpeg_dec_header_info_t info = {0};
    uint8_t *output = NULL;

    jpeg_dec_config_t config = DEFAULT_JPEG_DEC_CONFIG();
    config.output_type = JPEG_PIXEL_FORMAT_RGB565_LE;
    config.block_enable = true;

    result = jpeg_dec_open(&config, &decoder);
    if (result != JPEG_ERR_OK) {
        return (int)result;
    }

    io.inbuf = (uint8_t *)jpeg;
    io.inbuf_len = (int)jpeg_length;
    result = jpeg_dec_parse_header(decoder, &io, &info);
    if (result != JPEG_ERR_OK) {
        goto cleanup;
    }
    if (info.width == 0 || info.height == 0 || info.width % 8 != 0 || info.height % 8 != 0) {
        result = JPEG_ERR_INVALID_PARAM;
        goto cleanup;
    }
    *image_width = info.width;
    *image_height = info.height;

    int output_length = 0;
    int process_count = 0;
    result = jpeg_dec_get_outbuf_len(decoder, &output_length);
    if (result != JPEG_ERR_OK || output_length <= 0) {
        goto cleanup;
    }
    result = jpeg_dec_get_process_count(decoder, &process_count);
    if (result != JPEG_ERR_OK || process_count <= 0) {
        goto cleanup;
    }

    output = jpeg_calloc_align((size_t)output_length, 16);
    if (output == NULL) {
        result = JPEG_ERR_NO_MEM;
        goto cleanup;
    }
    io.outbuf = output;

    uint32_t output_y = 0;
    for (int block = 0; block < process_count; ++block) {
        result = jpeg_dec_process(decoder, &io);
        if (result != JPEG_ERR_OK) {
            goto cleanup;
        }
        if (io.out_size <= 0 || (size_t)io.out_size > (size_t)output_length ||
            io.out_size % ((int)info.width * 2) != 0 || output_y >= info.height) {
            result = JPEG_ERR_INVALID_PARAM;
            goto cleanup;
        }

        const size_t block_height = (size_t)io.out_size / ((size_t)info.width * 2);
        if (output_y + block_height > info.height ||
            !callback(output, (size_t)io.out_size, info.width, info.height,
                      (uint16_t)output_y, context)) {
            result = JPEG_ERR_FAIL;
            goto cleanup;
        }
        output_y += block_height;
    }
    if (output_y != info.height) {
        result = JPEG_ERR_INVALID_PARAM;
    }

cleanup:
    if (output != NULL) {
        jpeg_free_align(output);
    }
    jpeg_dec_close(decoder);
    return (int)result;
}

int pager_jpeg_decode_scaled(const uint8_t *jpeg, size_t jpeg_length,
                             pager_jpeg_block_callback_t callback, void *context,
                             uint16_t *image_width, uint16_t *image_height)
{
    if (jpeg == NULL || jpeg_length == 0 || jpeg_length > INT_MAX ||
        callback == NULL || image_width == NULL || image_height == NULL) {
        return -1;
    }

    jpeg_error_t result = JPEG_ERR_OK;
    jpeg_dec_handle_t decoder = NULL;
    jpeg_dec_io_t io = {0};
    jpeg_dec_header_info_t info = {0};
    uint8_t *output = NULL;

    jpeg_dec_config_t config = DEFAULT_JPEG_DEC_CONFIG();
    config.output_type = JPEG_PIXEL_FORMAT_RGB565_LE;
    config.scale.width = 480;
    config.scale.height = 272;

    result = jpeg_dec_open(&config, &decoder);
    if (result != JPEG_ERR_OK) {
        return (int)result;
    }

    io.inbuf = (uint8_t *)jpeg;
    io.inbuf_len = (int)jpeg_length;
    result = jpeg_dec_parse_header(decoder, &io, &info);
    if (result != JPEG_ERR_OK) {
        goto cleanup;
    }
    int output_length = 0;
    result = jpeg_dec_get_outbuf_len(decoder, &output_length);
    const int expected_output_length =
        (int)config.scale.width * (int)config.scale.height * 2;
    if (result != JPEG_ERR_OK || output_length != expected_output_length) {
        result = JPEG_ERR_INVALID_PARAM;
        goto cleanup;
    }

    output = jpeg_calloc_align((size_t)output_length, 16);
    if (output == NULL) {
        result = JPEG_ERR_NO_MEM;
        goto cleanup;
    }
    io.outbuf = output;
    result = jpeg_dec_process(decoder, &io);
    if (result != JPEG_ERR_OK) {
        goto cleanup;
    }
    if (io.out_size != expected_output_length) {
        result = JPEG_ERR_INVALID_PARAM;
        goto cleanup;
    }

    *image_width = config.scale.width;
    *image_height = config.scale.height;
    if (!callback(output, (size_t)io.out_size, config.scale.width,
                  config.scale.height, 0, context)) {
        result = JPEG_ERR_FAIL;
    }

cleanup:
    if (output != NULL) {
        jpeg_free_align(output);
    }
    jpeg_dec_close(decoder);
    return (int)result;
}

mod image;
mod input;
mod standby;
mod tile;
pub use image::{
    Rgb565AreaResizer, Rgb565BlockGeometry, decode_jpeg_scaled_rgb24, resize_rgb24_to_rgb565,
    resize_rgb565_le_block_row,
};
pub use input::{
    JoystickDirection, JoystickRepeater, TouchEffect, TouchEvent, TouchGesture, TouchTracker,
    classify_joystick,
};
pub use standby::{
    AREA_CELL_BUFFER_PIXELS, AREA_CELL_WIDTH, AREA_COLUMNS, AREA_IMAGE_HEIGHT, AREA_IMAGE_WIDTH,
    AREA_ROWS, Action, AreaCamera, AreaEditorVisualState, ConnectionStatus, HistoryEntry, Screen,
    Ui, demo_rectangle_for_cell, reconcile_history_snapshots,
};
pub use tile::{RENDER_TILE_HEIGHT, RENDER_TILE_PIXELS, Rgb565Tile};

pub const WIDTH: u32 = 480;
pub const HEIGHT: u32 = 320;

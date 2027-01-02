#[derive(Clone, PartialEq, Eq)]
pub enum CsmFileTransferEvent {
    Offer {
        size: u64,
        file_type: u16,
        setup_data: Vec<u8>,
    },
    Completed {
        data: Vec<u8>,
        size: u64,
        file_type: u16,
        setup_data: Vec<u8>,
    },
    Cancelled,
}

impl std::fmt::Debug for CsmFileTransferEvent {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Offer {
                size,
                file_type,
                setup_data,
            } => f
                .debug_struct("Offer")
                .field("size", size)
                .field("file_type", file_type)
                .field("setup_data_len", &setup_data.len())
                .finish(),
            Self::Completed {
                data,
                size,
                file_type,
                setup_data,
            } => f
                .debug_struct("Completed")
                .field("data_len", &data.len())
                .field("size", size)
                .field("file_type", file_type)
                .field("setup_data_len", &setup_data.len())
                .finish(),
            Self::Cancelled => f.write_str("Cancelled"),
        }
    }
}

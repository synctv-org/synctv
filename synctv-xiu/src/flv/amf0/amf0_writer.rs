use {
    super::{Amf0ValueType, Amf0WriteError, amf0_markers, errors::Amf0WriteErrorValue},
    crate::bytesio::bytes_writer::BytesWriter,
    byteorder::BigEndian,
    bytes::BytesMut,
    indexmap::IndexMap,
};

fn usize_to_u16(value: usize) -> Result<u16, Amf0WriteError> {
    u16::try_from(value).map_err(|_| Amf0WriteError {
        value: Amf0WriteErrorValue::NormalStringTooLong,
    })
}

#[derive(Default)]
pub struct Amf0Writer {
    writer: BytesWriter,
}

impl Amf0Writer {
    #[must_use]
    pub const fn new() -> Self {
        Self {
            writer: BytesWriter::new(),
        }
    }
    pub fn write_any(&mut self, value: &Amf0ValueType) -> Result<(), Amf0WriteError> {
        match *value {
            Amf0ValueType::Boolean(ref val) => self.write_bool(val),
            Amf0ValueType::Null => self.write_null(),
            Amf0ValueType::Undefined => self.write_undefined(),
            Amf0ValueType::Number(ref val) => self.write_number(val),
            Amf0ValueType::UTF8String(ref val) => self.write_string(val),
            Amf0ValueType::LongUTF8String(ref val) => self.write_long_string(val),
            Amf0ValueType::Object(ref val) => self.write_object(val),
            Amf0ValueType::EcmaArray(ref val) => self.write_eacm_array(val),
            Amf0ValueType::StrictArray(ref val) => self.write_strict_array(val),
            Amf0ValueType::END => Ok(()),
        }
    }

    pub fn write_number(&mut self, value: &f64) -> Result<(), Amf0WriteError> {
        self.writer.write_u8(amf0_markers::NUMBER)?;
        self.writer.write_f64::<BigEndian>(*value)?;
        Ok(())
    }

    pub fn write_bool(&mut self, value: &bool) -> Result<(), Amf0WriteError> {
        self.writer.write_u8(amf0_markers::BOOLEAN)?;
        self.writer.write_u8(u8::from(*value))?;
        Ok(())
    }

    pub fn write_string(&mut self, value: &String) -> Result<(), Amf0WriteError> {
        if value.len() > (u16::MAX as usize) {
            return Err(Amf0WriteError {
                value: Amf0WriteErrorValue::NormalStringTooLong,
            });
        }

        self.writer.write_u8(amf0_markers::STRING)?;
        self.writer
            .write_u16::<BigEndian>(usize_to_u16(value.len())?)?;
        self.writer.write(value.as_bytes())?;

        Ok(())
    }

    pub fn write_null(&mut self) -> Result<(), Amf0WriteError> {
        self.writer.write_u8(amf0_markers::NULL)?;
        Ok(())
    }

    pub fn write_undefined(&mut self) -> Result<(), Amf0WriteError> {
        self.writer.write_u8(amf0_markers::UNDEFINED)?;
        Ok(())
    }

    pub fn write_long_string(&mut self, value: &String) -> Result<(), Amf0WriteError> {
        self.writer.write_u8(amf0_markers::LONG_STRING)?;
        self.writer
            .write_u32::<BigEndian>(u32::try_from(value.len()).map_err(|_| Amf0WriteError {
                value: Amf0WriteErrorValue::NormalStringTooLong,
            })?)?;
        self.writer.write(value.as_bytes())?;

        Ok(())
    }

    pub fn write_strict_array(&mut self, values: &[Amf0ValueType]) -> Result<(), Amf0WriteError> {
        self.writer.write_u8(amf0_markers::STRICT_ARRAY)?;
        self.writer
            .write_u32::<BigEndian>(u32::try_from(values.len()).map_err(|_| Amf0WriteError {
                value: Amf0WriteErrorValue::NormalStringTooLong,
            })?)?;
        for value in values {
            self.write_any(value)?;
        }

        Ok(())
    }

    pub fn write_object_eof(&mut self) -> Result<(), Amf0WriteError> {
        self.writer
            .write_u24::<BigEndian>(u32::from(amf0_markers::OBJECT_END))?;
        Ok(())
    }

    pub fn write_object(
        &mut self,
        properties: &IndexMap<String, Amf0ValueType>,
    ) -> Result<(), Amf0WriteError> {
        self.writer.write_u8(amf0_markers::OBJECT)?;

        for (key, value) in properties {
            self.writer
                .write_u16::<BigEndian>(usize_to_u16(key.len())?)?;
            self.writer.write(key.as_bytes())?;
            self.write_any(value)?;
        }

        self.write_object_eof()?;
        Ok(())
    }

    pub fn write_eacm_array(
        &mut self,
        properties: &IndexMap<String, Amf0ValueType>,
    ) -> Result<(), Amf0WriteError> {
        self.writer.write_u8(amf0_markers::ECMA_ARRAY)?;
        self.writer
            .write_u32::<BigEndian>(u32::try_from(properties.len()).map_err(|_| {
                Amf0WriteError {
                    value: Amf0WriteErrorValue::NormalStringTooLong,
                }
            })?)?;

        for (key, value) in properties {
            self.writer
                .write_u16::<BigEndian>(usize_to_u16(key.len())?)?;
            self.writer.write(key.as_bytes())?;
            self.write_any(value)?;
        }

        self.write_object_eof()?;
        Ok(())
    }

    // pub async fn flush(&mut self) -> Result<(), Amf0WriteError> {
    //     self.writer.flush()?;
    // }

    pub fn extract_current_bytes(&mut self) -> BytesMut {
        self.writer.extract_current_bytes()
    }

    #[must_use]
    pub const fn len(&self) -> usize {
        self.writer.len()
    }

    #[must_use]
    pub const fn is_empty(&self) -> bool {
        self.len() == 0
    }
}

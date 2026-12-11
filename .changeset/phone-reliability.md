---
default: minor
---

Phone transfers are more reliable: each phone remembers the storage chosen for its root, free space is checked before copying, reads retry once after a momentary disconnect, cancelled uploads are aborted cleanly, and a partial rename says where the item now is. The WPD layer can now be tested against an in-memory device without a phone

<!-- zh-TW -->
手機傳輸更可靠：每支手機會記住為其根目錄選擇的儲存空間、複製前會檢查可用空間、短暫斷線後讀取會重試一次、取消的上傳會乾淨中止，部分重新命名會說明項目現在的位置。WPD 層現在可以用記憶體中的裝置測試，不需要實體手機

<!-- zh-CN -->
手机传输更可靠：每台手机会记住为其根目录选择的存储空间、复制前会检查可用空间、短暂断开后读取会重试一次、取消的上传会干净中止，部分重命名会说明项目现在的位置。WPD 层现在可以用内存中的设备测试，不需要实体手机

<!-- ru -->
Передача на телефон стала надежнее: телефон запоминает выбранное хранилище для своего корня, свободное место проверяется перед копированием, чтение один раз повторяется после короткого отключения, отмененная загрузка корректно прерывается, а частичное переименование сообщает, где теперь находится элемент. Слой WPD теперь можно тестировать на устройстве в памяти, без реального телефона

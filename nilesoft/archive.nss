// 7-Zip native Liquid Glass extract & compress menu (auto-discovers 7-Zip path from Registry)
$z7_dir = if(path.exists(path.join(reg.get('HKLM\SOFTWARE\7-Zip', 'Path'), '7zG.exe')),
	reg.get('HKLM\SOFTWARE\7-Zip', 'Path'),
	if(path.exists(path.join(reg.get('HKCU\SOFTWARE\7-Zip', 'Path'), '7zG.exe')),
		reg.get('HKCU\SOFTWARE\7-Zip', 'Path'),
		'C:\Program Files\7-Zip'))
$z7g = path.join($z7_dir, '7zG.exe')
$z7fm = path.join($z7_dir, '7zFM.exe')
$has_7z = path.exists($z7g)

// Remove duplicate legacy 7-Zip COM handler when native glass 7-Zip menu is active
modify(where=$has_7z find='7-Zip' vis=vis.remove)

menu(where=$has_7z type='file|dir' mode='multiple' title='7-Zip' image=$z7fm sep='both')
{
	item(type='file' mode='single'
		find='.zip|.7z|.rar|.tar|.gz|.tgz|.bz2|.xz|.iso|.cab|.wim|.zst|.jar|.apk|.lzma|.001'
		title='解压到当前文件夹'
		image=\uE118
		cmd=$z7g
		args='x "@sel.path" -o"@sel.dir"')
	item(type='file' mode='single'
		find='.zip|.7z|.rar|.tar|.gz|.tgz|.bz2|.xz|.iso|.cab|.wim|.zst|.jar|.apk|.lzma|.001'
		title='解压到 "@sel.file.title\"'
		image=\uE197
		cmd=$z7g
		args='x "@sel.path" -o"@sel.dir\@sel.file.title"')
	item(type='file' mode='single'
		find='.zip|.7z|.rar|.tar|.gz|.tgz|.bz2|.xz|.iso|.cab|.wim|.zst|.jar|.apk|.lzma|.001'
		title='用 7-Zip 打开压缩包'
		image=$z7fm
		cmd=$z7fm
		args='"@sel.path"')
	item(type='file' mode='single'
		find='.zip|.7z|.rar|.tar|.gz|.tgz|.bz2|.xz|.iso|.cab|.wim|.zst|.jar|.apk|.lzma|.001'
		title='测试压缩包'
		image=\uE0E7
		sep='after'
		cmd=$z7g
		args='t "@sel.path"')

	item(mode='multiple'
		title='压缩为 "@sel.file.title.zip"'
		image=\uE118
		cmd=$z7g
		args='a -tzip "@sel.dir\@sel.file.title.zip" @sel(true)')
	item(mode='multiple'
		title='压缩为 "@sel.file.title.7z"'
		image=\uE118
		cmd=$z7g
		args='a -t7z "@sel.dir\@sel.file.title.7z" @sel(true)')
}

document.addEventListener('DOMContentLoaded', () => {
    // Dom Elements
    const opdsUrlCode = document.getElementById('opds-url');
    const copyBtn = document.getElementById('copy-btn');
    const searchInput = document.getElementById('search-input');
    const clearSearch = document.getElementById('clear-search');
    const authorFilter = document.getElementById('author-filter');
    const tagFilter = document.getElementById('tag-filter');
    const booksGrid = document.getElementById('books-grid');
    const loadingSpinner = document.getElementById('loading-spinner');
    const emptyState = document.getElementById('empty-state');
    const booksCountBadge = document.getElementById('books-count-badge');
    const resetFiltersBtn = document.getElementById('reset-filters-btn');

    const helpToggle = document.getElementById('help-toggle');
    const helpModal = document.getElementById('help-modal');
    const helpClose = document.getElementById('help-close');

    let allBooks = [];

    // ===== THEME MANAGEMENT =====
    const themeToggle = document.getElementById('theme-toggle');
    const themeIcon = themeToggle.querySelector('i');
    const storedTheme = localStorage.getItem('aetheris-theme');

    function applyTheme(theme) {
        document.documentElement.setAttribute('data-theme', theme);
        if (theme === 'light') {
            themeIcon.className = 'fa-solid fa-moon';
            themeToggle.title = 'Mudar para tema escuro';
        } else {
            themeIcon.className = 'fa-solid fa-sun';
            themeToggle.title = 'Mudar para tema claro';
        }
    }

    // Initialize theme
    applyTheme(storedTheme === 'light' ? 'light' : 'dark');

    themeToggle.addEventListener('click', () => {
        const current = document.documentElement.getAttribute('data-theme') || 'dark';
        const next = current === 'dark' ? 'light' : 'dark';
        applyTheme(next);
        localStorage.setItem('aetheris-theme', next);
    });

    // ===== HELP MODAL =====
    function openHelp() {
        helpModal.classList.add('open');
        helpModal.setAttribute('aria-hidden', 'false');
        document.body.style.overflow = 'hidden';
    }

    function closeHelp() {
        helpModal.classList.remove('open');
        helpModal.setAttribute('aria-hidden', 'true');
        document.body.style.overflow = '';
    }

    helpToggle.addEventListener('click', openHelp);
    helpClose.addEventListener('click', closeHelp);
    helpModal.addEventListener('click', (e) => {
        if (e.target === helpModal) closeHelp();
    });
    document.addEventListener('keydown', (e) => {
        if (e.key === 'Escape') {
            if (helpModal.classList.contains('open')) closeHelp();
            closePopover();
        }
    });

    // 1. Dynamic IP & URL setup
    const hostUrl = window.location.origin;
    const opdsUrl = `${hostUrl}/opds`;
    opdsUrlCode.textContent = opdsUrl;

    // Copy to clipboard
    copyBtn.addEventListener('click', () => {
        navigator.clipboard.writeText(opdsUrl).then(() => {
            const icon = copyBtn.querySelector('i');
            icon.className = 'fa-solid fa-check';
            copyBtn.style.color = '#10b981';

            setTimeout(() => {
                icon.className = 'fa-regular fa-copy';
                copyBtn.style.color = '';
            }, 2000);
        }).catch(err => {
            console.error('Could not copy text: ', err);
        });
    });

    // 2. Fetch Authors for filter
    fetch('/api/authors')
        .then(res => res.json())
        .then(authors => {
            authors.forEach(auth => {
                const opt = document.createElement('option');
                opt.value = auth.name;
                opt.textContent = `${auth.name} (${auth.book_count})`;
                authorFilter.appendChild(opt);
            });
        })
        .catch(err => console.error('Error fetching authors:', err));

    // 3. Fetch Tags for filter
    fetch('/api/tags')
        .then(res => res.json())
        .then(tags => {
            tags.forEach(t => {
                const opt = document.createElement('option');
                opt.value = t.name;
                opt.textContent = `${t.name} (${t.book_count})`;
                tagFilter.appendChild(opt);
            });
        })
        .catch(err => console.error('Error fetching tags:', err));

    // 4. Fetch all books and render
    fetch('/api/books')
        .then(res => res.json())
        .then(books => {
            allBooks = books;
            loadingSpinner.style.display = 'none';
            booksGrid.style.display = 'block';
            renderBooks(allBooks);
        })
        .catch(err => {
            console.error('Error fetching books:', err);
            loadingSpinner.innerHTML = `<i class="fa-solid fa-triangle-exclamation" style="font-size: 2.5rem; color: #ef4444;"></i><p>Erro ao carregar os livros. Verifique se o servidor está rodando.</p>`;
        });

    // Render Books Helper
    function renderBooks(booksToRender) {
        booksGrid.innerHTML = '';
        booksCountBadge.textContent = booksToRender.length;
        closePopover();

        if (booksToRender.length === 0) {
            booksGrid.style.display = 'none';
            emptyState.style.display = 'flex';
            return;
        }

        emptyState.style.display = 'none';
        booksGrid.style.display = 'block';

        booksToRender.forEach(book => {
            const card = document.createElement('div');
            card.className = 'book-card';
            card.setAttribute('role', 'button');
            card.setAttribute('tabindex', '0');
            card.setAttribute('aria-label', book.title);
            card.title = book.title;

            // Cover
            const coverWrapper = document.createElement('div');
            coverWrapper.className = 'book-cover-wrapper';
            const img = document.createElement('img');
            img.src = `/cover/${book.id}`;
            img.alt = book.title;
            img.className = 'book-cover';
            img.loading = 'lazy';
            coverWrapper.appendChild(img);

            // Overlay de dados (sombra + título/autor) no hover
            const overlay = document.createElement('div');
            overlay.className = 'book-overlay';

            const title = document.createElement('div');
            title.className = 'book-overlay-title';
            title.textContent = book.title;

            const author = document.createElement('div');
            author.className = 'book-overlay-author';
            author.textContent = book.authors.join(' & ');

            overlay.appendChild(title);
            overlay.appendChild(author);
            coverWrapper.appendChild(overlay);
            card.appendChild(coverWrapper);

            // Clique = download
            card.addEventListener('click', (e) => {
                if (e.target.closest('.book-popover')) return;
                onBookClick(card, book);
            });
            card.addEventListener('keydown', (e) => {
                if (e.key === 'Enter' || e.key === ' ') {
                    e.preventDefault();
                    onBookClick(card, book);
                }
            });

            booksGrid.appendChild(card);
        });
    }

    // Download / popover de formatos
    function downloadUrl(book, fmt) {
        return `/book/${book.id}/${fmt.toLowerCase()}`;
    }

    let activePopover = null;

    function closePopover() {
        if (activePopover) {
            activePopover.remove();
            activePopover = null;
        }
    }

    function onBookClick(card, book) {
        const formats = Object.keys(book.formats);
        if (formats.length === 0) {
            return;
        }
        if (formats.length === 1) {
            window.location.href = downloadUrl(book, formats[0]);
            return;
        }
        // Mais de um formato: mostra menu de escolha
        showPopover(card, book, formats);
    }

    function showPopover(card, book, formats) {
        closePopover();
        const popover = document.createElement('div');
        popover.className = 'book-popover';

        const label = document.createElement('span');
        label.className = 'book-popover-label';
        label.textContent = 'Baixar:';
        popover.appendChild(label);

        formats.forEach(fmt => {
            const a = document.createElement('a');
            a.href = downloadUrl(book, fmt);
            a.textContent = fmt;
            a.className = 'btn-download';
            a.title = `Baixar ${fmt}`;
            popover.appendChild(a);
        });

        card.appendChild(popover);
        activePopover = popover;
    }

    // Fecha o popover ao clicar fora
    document.addEventListener('click', (e) => {
        if (activePopover && !activePopover.contains(e.target) && !e.target.closest('.book-card')) {
            closePopover();
        }
    });

    // Filter Logic
    function filterBooks() {
        const query = searchInput.value.toLowerCase().trim();
        const selectedAuthor = authorFilter.value;
        const selectedTag = tagFilter.value;

        // Toggle clear search button
        clearSearch.style.display = query ? 'block' : 'none';

        const filtered = allBooks.filter(book => {
            // Text Search matching Title, Authors or Tags
            const matchesQuery = !query ||
                book.title.toLowerCase().includes(query) ||
                book.authors.some(a => a.toLowerCase().includes(query)) ||
                book.tags.some(t => t.toLowerCase().includes(query));

            // Author filter
            const matchesAuthor = !selectedAuthor || book.authors.includes(selectedAuthor);

            // Tag filter
            const matchesTag = !selectedTag || book.tags.includes(selectedTag);

            return matchesQuery && matchesAuthor && matchesTag;
        });

        renderBooks(filtered);
    }

    // Event Listeners for Filters
    searchInput.addEventListener('input', filterBooks);
    authorFilter.addEventListener('change', filterBooks);
    tagFilter.addEventListener('change', filterBooks);

    clearSearch.addEventListener('click', () => {
        searchInput.value = '';
        filterBooks();
    });

    // Reset Filters
    function resetFilters() {
        searchInput.value = '';
        authorFilter.value = '';
        tagFilter.value = '';
        filterBooks();
    }

    resetFiltersBtn.addEventListener('click', resetFilters);
});

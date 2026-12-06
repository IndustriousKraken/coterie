/**
 * Main page JavaScript for HEHC public site
 */

// Store for full content to show in modals
const contentStore = {
    events: {},
    announcements: {}
};

// Calendar state
let calendarDate = new Date();
let calendarEvents = [];

document.addEventListener('DOMContentLoaded', () => {
    // Apply configuration to dynamic elements
    applyConfig();

    // Create modal element
    createModal();

    // Load upcoming events on homepage
    if (document.getElementById('events-list')) {
        loadUpcomingEvents();
    }

    // Load announcements on homepage
    if (document.getElementById('announcements-list')) {
        loadAnnouncements();
    }

    // Handle signup form
    const signupForm = document.getElementById('signup-form');
    if (signupForm) {
        signupForm.addEventListener('submit', handleSignup);
    }

    // Load all events on events page
    if (document.getElementById('all-events-list')) {
        loadAllEvents();
    }

    // Initialize calendar on calendar page
    if (document.getElementById('calendar-grid')) {
        initCalendar();
    }

    // Update typing animation text after delay
    setTimeout(() => {
        const typingEl = document.querySelector('.typing');
        if (typingEl) {
            typingEl.textContent = 'System ready. Welcome, human.';
        }
    }, 2000);
});

/**
 * Apply configuration values to page elements
 */
function applyConfig() {
    // Set Member Portal link
    const portalLink = document.getElementById('portal-link');
    if (portalLink) {
        if (window.COTERIE_PORTAL_URL) {
            portalLink.href = window.COTERIE_PORTAL_URL;
        } else {
            // Hide the link if no portal URL configured
            portalLink.parentElement.style.display = 'none';
        }
    }

    // Set iCal download link (calendar page)
    const icalDownload = document.getElementById('ical-download');
    if (icalDownload) {
        icalDownload.href = CoterieAPI.getCalendarFeedUrl();
    }

    // Set feed links (homepage)
    const calendarFeedLink = document.getElementById('calendar-feed-link');
    if (calendarFeedLink) {
        calendarFeedLink.href = CoterieAPI.getCalendarFeedUrl();
    }

    const rssFeedLink = document.getElementById('rss-feed-link');
    if (rssFeedLink) {
        const rssUrl = CoterieAPI.getRssFeedUrl();
        rssFeedLink.href = rssUrl;
        rssFeedLink.addEventListener('click', (e) => {
            e.preventDefault();
            navigator.clipboard.writeText(rssUrl).then(() => {
                const originalText = rssFeedLink.textContent;
                rssFeedLink.textContent = 'URL copied!';
                setTimeout(() => {
                    rssFeedLink.textContent = originalText;
                }, 2000);
            }).catch(() => {
                // Fallback: open in new tab if clipboard fails
                window.open(rssUrl, '_blank');
            });
        });
    }
}

/**
 * Create the modal element
 */
function createModal() {
    const modal = document.createElement('div');
    modal.id = 'detail-modal';
    modal.className = 'modal-overlay';
    modal.innerHTML = `
        <div class="modal">
            <div class="modal-header">
                <h3 id="modal-title"></h3>
                <button class="modal-close" onclick="closeModal()">&times;</button>
            </div>
            <div class="modal-body">
                <div id="modal-meta" class="modal-meta"></div>
                <div id="modal-content" class="modal-content"></div>
            </div>
        </div>
    `;
    document.body.appendChild(modal);

    // Close on overlay click
    modal.addEventListener('click', (e) => {
        if (e.target === modal) closeModal();
    });

    // Close on escape key
    document.addEventListener('keydown', (e) => {
        if (e.key === 'Escape') closeModal();
    });
}

/**
 * Show the modal with event details
 */
function showEventModal(eventId) {
    const event = contentStore.events[eventId];
    if (!event) return;

    const date = new Date(event.start_time);
    const dateStr = date.toLocaleDateString('en-US', {
        weekday: 'long',
        month: 'long',
        day: 'numeric',
        year: 'numeric'
    });
    const timeStr = date.toLocaleTimeString('en-US', {
        hour: 'numeric',
        minute: '2-digit'
    });

    const imageHtml = event.image_url
        ? `<img src="${getImageUrl(event.image_url)}" alt="" class="modal-image">`
        : '';

    document.getElementById('modal-title').textContent = event.title;
    document.getElementById('modal-meta').innerHTML = `
        ${imageHtml}
        <p><span class="label">Type:</span> <span class="value">${escapeHtml(event.event_type || 'Event')}</span></p>
        <p><span class="label">Date:</span> <span class="value">${dateStr}</span></p>
        <p><span class="label">Time:</span> <span class="value">${timeStr}</span></p>
        ${event.location ? `<p><span class="label">Location:</span> <span class="value">${escapeHtml(event.location)}</span></p>` : ''}
    `;
    document.getElementById('modal-content').textContent = event.description || 'No description available.';

    document.getElementById('detail-modal').classList.add('active');
    document.body.style.overflow = 'hidden';
}

/**
 * Show the modal with announcement details
 */
function showAnnouncementModal(announcementId) {
    const announcement = contentStore.announcements[announcementId];
    if (!announcement) return;

    const date = new Date(announcement.published_at || announcement.created_at);
    const dateStr = date.toLocaleDateString('en-US', {
        weekday: 'long',
        month: 'long',
        day: 'numeric',
        year: 'numeric'
    });

    const imageHtml = announcement.image_url
        ? `<img src="${getImageUrl(announcement.image_url)}" alt="" class="modal-image">`
        : '';

    document.getElementById('modal-title').textContent = announcement.title;
    document.getElementById('modal-meta').innerHTML = `
        ${imageHtml}
        <p><span class="label">Published:</span> <span class="value">${dateStr}</span></p>
    `;
    document.getElementById('modal-content').textContent = announcement.content || 'No content available.';

    document.getElementById('detail-modal').classList.add('active');
    document.body.style.overflow = 'hidden';
}

/**
 * Close the modal
 */
function closeModal() {
    document.getElementById('detail-modal').classList.remove('active');
    document.body.style.overflow = '';
}

/**
 * Load and display upcoming events
 */
async function loadUpcomingEvents() {
    const container = document.getElementById('events-list');

    try {
        const events = await CoterieAPI.getEvents({ limit: 3 });

        if (events.length === 0) {
            container.innerHTML = '<p class="no-data">No upcoming events scheduled. Check back soon!</p>';
            return;
        }

        // Store events for modal access
        events.forEach(e => contentStore.events[e.id] = e);

        container.innerHTML = events.map(event => createEventCard(event)).join('');
    } catch (error) {
        container.innerHTML = `
            <div class="error">
                <p>ERROR: Unable to connect to event database.</p>
                <p class="error-detail">${error.message}</p>
            </div>
        `;
    }
}

/**
 * Load all events for the events page
 */
async function loadAllEvents() {
    const container = document.getElementById('all-events-list');

    try {
        const events = await CoterieAPI.getEvents({ limit: 50 });

        if (events.length === 0) {
            container.innerHTML = '<p class="no-data">No upcoming events scheduled. Check back soon!</p>';
            return;
        }

        // Store events for modal access
        events.forEach(e => contentStore.events[e.id] = e);

        container.innerHTML = events.map(event => createEventCard(event)).join('');
    } catch (error) {
        container.innerHTML = `
            <div class="error">
                <p>ERROR: Unable to connect to event database.</p>
                <p class="error-detail">${error.message}</p>
            </div>
        `;
    }
}

/**
 * Create HTML for an event card
 */
function createEventCard(event) {
    const date = new Date(event.start_time);
    const dateStr = date.toLocaleDateString('en-US', {
        weekday: 'short',
        month: 'short',
        day: 'numeric'
    });
    const timeStr = date.toLocaleTimeString('en-US', {
        hour: 'numeric',
        minute: '2-digit'
    });

    const maxLength = 150;
    const fullDescription = event.description || '';
    const needsTruncation = fullDescription.length > maxLength;
    const displayDescription = needsTruncation
        ? truncate(fullDescription, maxLength)
        : fullDescription;

    const readMoreLink = needsTruncation
        ? `<span class="read-more" onclick="showEventModal('${escapeHtml(event.id)}')">[more...]</span>`
        : '';

    const imageHtml = event.image_url
        ? `<div class="event-thumbnail"><img src="${getImageUrl(event.image_url)}" alt="" onclick="showEventModal('${escapeHtml(event.id)}')"></div>`
        : '';

    return `
        <div class="event-card">
            ${imageHtml}
            <span class="event-type">${escapeHtml(event.event_type || 'event')}</span>
            <h3>${escapeHtml(event.title)}</h3>
            <p class="event-date">${dateStr} @ ${timeStr}</p>
            ${event.location ? `<p class="event-location">Location: ${escapeHtml(event.location)}</p>` : ''}
            ${displayDescription ? `<p class="event-description">${escapeHtml(displayDescription)}${readMoreLink}</p>` : ''}
        </div>
    `;
}

/**
 * Load and display recent announcements
 */
async function loadAnnouncements() {
    const container = document.getElementById('announcements-list');

    try {
        // Fetch public announcements and private count in parallel
        const privateCountPromise = typeof CoterieAPI.getPrivateAnnouncementCount === 'function'
            ? CoterieAPI.getPrivateAnnouncementCount().catch(() => ({ count: 0 }))
            : Promise.resolve({ count: 0 });

        const [announcements, privateCountResult] = await Promise.all([
            CoterieAPI.getAnnouncements({ limit: 3 }),
            privateCountPromise
        ]);

        let html = '';

        // Show members-only teaser if there are private announcements
        if (privateCountResult.count > 0) {
            const baseUrl = window.COTERIE_PORTAL_URL || window.COTERIE_API_URL || '';
            const plural = privateCountResult.count === 1 ? '' : 's';
            html += `
                <div class="members-only-teaser">
                    <span class="lock-icon">&#128274;</span>
                    <span>${privateCountResult.count} members-only announcement${plural}</span>
                    <a href="${baseUrl}/portal/announcements">Log in to view</a>
                </div>
            `;
        }

        if (announcements.length === 0 && privateCountResult.count === 0) {
            container.innerHTML = '<p class="no-data">No recent announcements.</p>';
            return;
        }

        // Store announcements for modal access
        announcements.forEach(a => contentStore.announcements[a.id] = a);

        html += announcements.map(ann => createAnnouncementCard(ann)).join('');
        container.innerHTML = html;
    } catch (error) {
        container.innerHTML = `
            <div class="error">
                <p>ERROR: Unable to fetch announcements.</p>
                <p class="error-detail">${error.message}</p>
            </div>
        `;
    }
}

/**
 * Create HTML for an announcement card
 */
function createAnnouncementCard(announcement) {
    const date = new Date(announcement.published_at || announcement.created_at);
    const dateStr = date.toLocaleDateString('en-US', {
        month: 'short',
        day: 'numeric',
        year: 'numeric'
    });

    const maxLength = 200;
    const fullContent = announcement.content || '';
    const needsTruncation = fullContent.length > maxLength;
    const displayContent = needsTruncation
        ? truncate(fullContent, maxLength)
        : fullContent;

    const readMoreLink = needsTruncation
        ? `<span class="read-more" onclick="showAnnouncementModal('${escapeHtml(announcement.id)}')">[more...]</span>`
        : '';

    const imageHtml = announcement.image_url
        ? `<img src="${getImageUrl(announcement.image_url)}" alt="" class="announcement-thumbnail" onclick="showAnnouncementModal('${escapeHtml(announcement.id)}')">`
        : '';

    return `
        <div class="announcement">
            ${imageHtml}
            <div class="announcement-body">
                <h3>${escapeHtml(announcement.title)}</h3>
                <p class="announcement-date">${dateStr}</p>
                <p class="announcement-content">${escapeHtml(displayContent)}${readMoreLink}</p>
            </div>
        </div>
    `;
}

/**
 * Handle signup form submission
 */
async function handleSignup(e) {
    e.preventDefault();

    const form = e.target;
    const submitBtn = form.querySelector('button[type="submit"]');
    const messageEl = document.getElementById('signup-message');

    // Gather form data
    const data = {
        email: form.email.value,
        username: form.username.value,
        full_name: form.full_name.value,
        password: form.password.value,
        membership_type: form.membership_type.value
    };

    // Validate password match
    if (form.password.value !== form.password_confirm.value) {
        showMessage(messageEl, 'ERROR: Passwords do not match.', 'error');
        return;
    }

    // Disable form during submission
    submitBtn.disabled = true;
    submitBtn.textContent = 'Processing...';
    messageEl.innerHTML = '';

    try {
        // A 201 means "accepted", not "account created": Coterie answers the
        // same whether or not the address already has an account, and says
        // which by email. So the message only sends the visitor to their inbox.
        await CoterieAPI.signup(data);
        showMessage(messageEl, 'SUCCESS: Thanks! Check your email to continue.', 'success');
        form.reset();
    } catch (error) {
        showMessage(messageEl, `ERROR: ${error.message}`, 'error');
    } finally {
        submitBtn.disabled = false;
        submitBtn.textContent = 'Submit Application';
    }
}

/**
 * Show a message to the user
 */
function showMessage(element, message, type = 'info') {
    element.className = `message message-${type}`;
    element.innerHTML = `<p>${escapeHtml(message)}</p>`;
}

/**
 * Truncate text to a maximum length
 */
function truncate(text, maxLength) {
    if (text.length <= maxLength) return text;
    return text.substring(0, maxLength).trim() + '...';
}

/**
 * Escape HTML to prevent XSS
 */
function escapeHtml(text) {
    const div = document.createElement('div');
    div.textContent = text;
    return div.innerHTML;
}

/**
 * Get full image URL from image path
 * Handles both relative paths (uploads/...) and absolute URLs (https://...)
 */
function getImageUrl(imagePath) {
    if (!imagePath) return '';
    // If it's already a full URL, return as-is
    if (imagePath.startsWith('http://') || imagePath.startsWith('https://')) {
        return imagePath;
    }
    // Otherwise, prepend the API URL
    const baseUrl = window.COTERIE_API_URL || '';
    return `${baseUrl}/${imagePath}`;
}

// =============================================================================
// Calendar Functions
// =============================================================================

/**
 * Initialize the calendar
 */
async function initCalendar() {
    try {
        // Load events for a wide range (6 months back, 12 months forward)
        const events = await CoterieAPI.getEvents({ limit: 200 });
        calendarEvents = events;

        // Store events for modal access
        events.forEach(e => contentStore.events[e.id] = e);

        renderCalendar();
    } catch (error) {
        document.getElementById('calendar-grid').innerHTML = `
            <div class="error" style="grid-column: 1 / -1; padding: 2rem;">
                <p>ERROR: Unable to load calendar data.</p>
                <p>${error.message}</p>
            </div>
        `;
    }
}

/**
 * Render the calendar grid
 */
function renderCalendar() {
    const grid = document.getElementById('calendar-grid');
    const title = document.getElementById('calendar-title');

    const year = calendarDate.getFullYear();
    const month = calendarDate.getMonth();

    // Update title
    const monthNames = ['January', 'February', 'March', 'April', 'May', 'June',
                        'July', 'August', 'September', 'October', 'November', 'December'];
    title.textContent = `${monthNames[month]} ${year}`;

    // Build grid HTML
    let html = '';

    // Day headers
    const dayNames = ['Sun', 'Mon', 'Tue', 'Wed', 'Thu', 'Fri', 'Sat'];
    dayNames.forEach(day => {
        html += `<div class="calendar-day-header">${day}</div>`;
    });

    // Get first day of month and total days
    const firstDay = new Date(year, month, 1);
    const lastDay = new Date(year, month + 1, 0);
    const startDayOfWeek = firstDay.getDay();
    const totalDays = lastDay.getDate();

    // Get today for highlighting
    const today = new Date();
    const isCurrentMonth = today.getFullYear() === year && today.getMonth() === month;

    // Previous month days
    const prevMonthLastDay = new Date(year, month, 0).getDate();
    for (let i = startDayOfWeek - 1; i >= 0; i--) {
        const dayNum = prevMonthLastDay - i;
        html += `<div class="calendar-day other-month">
            <div class="calendar-day-number">${dayNum}</div>
        </div>`;
    }

    // Current month days
    for (let day = 1; day <= totalDays; day++) {
        const isToday = isCurrentMonth && today.getDate() === day;
        const dayEvents = getEventsForDay(year, month, day);

        html += `<div class="calendar-day${isToday ? ' today' : ''}">
            <div class="calendar-day-number">${day}</div>
            ${renderDayEvents(dayEvents)}
        </div>`;
    }

    // Next month days (fill remaining grid)
    const totalCells = startDayOfWeek + totalDays;
    const remainingCells = totalCells % 7 === 0 ? 0 : 7 - (totalCells % 7);
    for (let i = 1; i <= remainingCells; i++) {
        html += `<div class="calendar-day other-month">
            <div class="calendar-day-number">${i}</div>
        </div>`;
    }

    grid.innerHTML = html;
}

/**
 * Get events for a specific day
 */
function getEventsForDay(year, month, day) {
    return calendarEvents.filter(event => {
        const eventDate = new Date(event.start_time);
        return eventDate.getFullYear() === year &&
               eventDate.getMonth() === month &&
               eventDate.getDate() === day;
    });
}

/**
 * Render events for a calendar day cell
 */
function renderDayEvents(events) {
    if (events.length === 0) return '';

    const maxVisible = 2;
    let html = '';

    events.slice(0, maxVisible).forEach(event => {
        const time = new Date(event.start_time).toLocaleTimeString('en-US', {
            hour: 'numeric',
            minute: '2-digit'
        });

        html += `
            <div class="calendar-event" onclick="showEventModal('${escapeHtml(event.id)}')" title="${escapeHtml(event.title)}">
                <span class="calendar-event-time">${time}</span>
                ${escapeHtml(event.title)}
            </div>
        `;
    });

    if (events.length > maxVisible) {
        html += `<div class="calendar-more" onclick="showDayEvents(${events.map(e => `'${e.id}'`).join(',')})">+${events.length - maxVisible} more</div>`;
    }

    return html;
}

/**
 * Navigate to previous month
 */
function previousMonth() {
    calendarDate.setMonth(calendarDate.getMonth() - 1);
    renderCalendar();
}

/**
 * Navigate to next month
 */
function nextMonth() {
    calendarDate.setMonth(calendarDate.getMonth() + 1);
    renderCalendar();
}

/**
 * Navigate to today
 */
function goToToday() {
    calendarDate = new Date();
    renderCalendar();
}

/**
 * Show multiple events for a day (when clicking "+N more")
 */
function showDayEvents(...eventIds) {
    // For now, just show the first event. Could enhance to show a list.
    if (eventIds.length > 0) {
        showEventModal(eventIds[0]);
    }
}
